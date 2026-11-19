# std::fs

> Modified for this project bundle from [full-stack-skills/rust-skills](https://github.com/full-stack-skills/rust-skills/tree/b8a6af74af28ee86b8cbbbc3075cde0b31a5155e) (Apache-2.0): Corrected nonexistent standard-library ReadExt reference. Corrected metadata semantics. Qualified filesystem replacement guarantees.

## Common Operations

- Small files: `read`, `read_to_string`, and `write`
- Streaming large files: Use the `File` type with `BufReader` / `BufWriter`
  - Import the appropriate `std::io::Read`, `Write`, or `BufRead` trait; `std::io::ReadExt` is not a standard-library trait.
- Directories: `create_dir_all`, `read_dir`, and `remove_dir`
- Metadata: `metadata` follows symlinks; `symlink_metadata` describes the symlink itself.
- Replacement: Write to a temporary file and rename when the target filesystem/platform provides the required atomicity; durability may also require syncing the file and parent directory.

## Rules

- Do not swallow `io::Error` in library code; preserve the path and operation context.
- When handling symbolic links, explicitly use either `metadata` or `symlink_metadata`.
- Assume that `read_dir` does **not** guarantee a stable order of results; sort directories deterministically if needed.
- Before deleting, overwriting, or performing recursive operations on files/directories, verify the exact target to avoid unintended glob pattern matching.
- In security-sensitive code, be cautious about TOCTOU (Time-of-check-to-time-of-use) race conditions when checking permissions after a file operation completes.

Official source: https://doc.rust-lang.org/std/fs/
