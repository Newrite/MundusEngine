# Editor HLOD

[hlod.rs](../hlod.rs) stages derived products and accepts completed work only
for the current effective placement source. It shares product identities,
storage, and runtime admission with the packed world path.

- [source.rs](source.rs) verifies the cooked baseline and tracks the editor's
  current net pose overrides.
- [forest.rs](forest.rs) identifies affected forest cells, rebuilds products,
  and offers them against the live placement authority.
- [tests.rs](tests.rs) covers coalescing, cancellation, locks, and acceptance
  after moves and undo. [Upper-tier case](tests/README.md)
