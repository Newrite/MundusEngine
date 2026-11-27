# Scoped forest projection

[forest_projection.rs](../forest_projection.rs) resolves per-pass source
replacement against the current placement and prepared product identities.

- [scoped.rs](scoped.rs) builds and retains scoped projections, including
  resumable partial work and the source standby needed by uncovered regions.
  A complete root reuses its projected sections and view texture floors while
  the accepted cut, page bindings, and retained standby are current. Partial
  roots continue preparing the remaining sections under the shared bound.
- [receipts.rs](receipts.rs) records actual pass coverage, draw binding, and
  source admission for validation.
