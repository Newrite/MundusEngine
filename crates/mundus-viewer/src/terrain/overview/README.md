# Coarse terrain overview

[overview.rs](../overview.rs) admits coarse pages, confirms their render
preparation, and applies complete overview cuts. The owner checks coverage
before replacing the currently visible cut.

- [edit.rs](edit.rs) coordinates coarse and near replacement when the edit
  crosses page boundaries.
- [tests.rs](tests.rs) covers startup and bounded overview work. [Live editor
  regression cases](tests/README.md)
