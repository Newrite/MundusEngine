# Forest views

[forest_view.rs](../forest_view.rs) installs forest render consumers and owns the startup packet frontier for the player eye. Each consumer keeps ordinary coverage until it can submit a complete replacement for its own view.

- [frontier.rs](frontier.rs) selects a complete source, child, or parent cut for one scoped view using the supplied readiness proof.
- [runtime.rs](runtime.rs) composes live cuts for multiple roots and eyes over shared prepared geometry. [Runtime modules](runtime/README.md).
- [reflection.rs](reflection.rs) prepares reflected color cuts and observes their submission.
- [sparse.rs](sparse.rs) applies per-view admissions to the ordinary placement projection and restores fallback.
- [shadow.rs](shadow.rs) admits a bounded opaque startup packet into the normal directional C3 pass and verifies the stock fallback. [Stock visibility replay](shadow/README.md).
- [upper.rs](upper.rs) prepares a fully visible upper tier from authenticated slabs. [Upper tier modules](upper/README.md).

Per-tree draws preserve the packet's parallel member IDs and poses. Editor model staging resolves
those IDs against the current authored room and attaches one picking tag per uploaded pose, in
physical row order. Child and parent aliases share the identity of the corresponding source member.
A reconstructed regional mesh has coverage proof for its donors and no individual picking tag.

[forest_spatial.rs](../forest_spatial.rs) provides validated footprints, proxy bounds, and prefetch queries for authenticated tier plans. Discovery and CPU preparation live in [forest discovery](../forest_discovery/README.md) and [forest tier preparation](../forest_tier_startup/README.md).
