# Coarse terrain overview

[overview.rs](../overview.rs) admits coarse pages, confirms their render
preparation, and applies complete overview cuts. The owner checks coverage
before replacing the currently visible cut. During continuous direct motion,
an admitted startup or refined cut can finish while it is near the eye and
making progress. Publication retains a complete cover and the next request
uses the current eye.

- [edit.rs](edit.rs) coordinates coarse and near replacement when the edit
  crosses page boundaries.
- [tests.rs](tests.rs) covers startup and bounded overview work. [Live editor
  regression cases](tests/README.md)
