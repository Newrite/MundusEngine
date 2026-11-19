# Type Conversion

> Modified for this project bundle from [full-stack-skills/rust-skills](https://github.com/full-stack-skills/rust-skills/tree/b8a6af74af28ee86b8cbbbc3075cde0b31a5155e) (Apache-2.0): Replaced invalid orphan-rule and TryFrom examples with valid local-type conversions; corrected conversion semantics.

## Choosing the Operation

- Implement `From<T> for U` for an infallible, unsurprising conversion; the blanket implementation provides `Into<U> for T`.
- Implement `TryFrom<T> for U` when conversion can fail. Its method returns `Result<U, Error>`; the trait is not implemented for that result merely to express failure.
- Respect the orphan rules: a local wrapper type can carry a conversion involving foreign types.
- Use `AsRef<T>` or `AsMut<T>` for suitable cheap borrowed views; `into_*` conventionally consumes ownership, `as_*` borrows, and `to_*` may allocate or copy.
- Integer `as` casts have specified truncation/sign behavior. Use `TryFrom` when an out-of-range value must be rejected; use an intentional cast when its semantics are appropriate and clear.

## Local Types and Checked Conversions

```rust
use std::convert::TryFrom;

struct Count(u32);

impl From<u32> for Count {
    fn from(value: u32) -> Self { Self(value) }
}

impl TryFrom<i64> for Count {
    type Error = std::num::TryFromIntError;

    fn try_from(value: i64) -> Result<Self, Self::Error> {
        u32::try_from(value).map(Self)
    }
}

fn checked_count(value: i64) -> Result<Count, std::num::TryFromIntError> {
    Count::try_from(value)
}

fn print_text(value: impl AsRef<str>) {
    println!("{}", value.as_ref());
}
```

Generic `AsRef<Path>` or `Into<String>` inputs can be convenient, but use them when flexibility helps callers. Preserve relevant error causes and context at boundaries. For raw-pointer or ABI conversions, consult `rust-unsafe-ffi` if installed or the Rust Reference.

Official documentation: https://doc.rust-lang.org/std/convert/
