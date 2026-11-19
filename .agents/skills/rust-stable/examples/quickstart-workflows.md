# Quick Start Workflows

> Modified for this project bundle from [full-stack-skills/rust-skills](https://github.com/full-stack-skills/rust-skills/tree/b8a6af74af28ee86b8cbbbc3075cde0b31a5155e) (Apache-2.0): Prevented toy CSV example from being mistaken for lossless production record ingestion.

## Create a new project

```bash
cargo new my-app
cd my-app
cargo run
```

## Read a file

```rust
use std::fs;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let contents = fs::read_to_string("data.txt")?;
    for line in contents.lines() {
        println!("{line}");
    }
    Ok(())
}
```

## Parse a Restricted Comma-Separated Example

This teaching example only handles simple unquoted fields and drops malformed rows. It is not a general CSV parser or a recommended record-loading policy. For real CSV, use a conforming parser and explicit diagnostics.

```rust
use std::fs;

struct Record { name: String, age: u32 }

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let contents = fs::read_to_string("data.csv")?;
    let records: Vec<Record> = contents
        .lines()
        .skip(1)                         // header
        .filter_map(|line| {
            let parts: Vec<&str> = line.split(',').collect();
            Some(Record {
                name: parts.first()?.to_string(),
                age: parts.get(1)?.parse().ok()?,
            })
        })
        .collect();
    Ok(())
}
```
