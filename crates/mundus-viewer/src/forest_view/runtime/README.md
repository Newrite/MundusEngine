# Live forest cuts

[runtime.rs](../runtime.rs) combines model and source-range proofs for one eye. The shared model bank supplies geometry across consumers. The main eye, mirror, and each directional group independently own their coverage selection and submission receipts.

The main eye can replace 256, 512 and 1024 m forest regions with one indexed
opaque model row per ready regional mesh. The cut certifies the product's
canonical donor runs against the exact stock ranges independently of the row
count and material of the replacement. The renderer offers ownership only
after it verifies current mesh slices, model storage, deferred material and
stock fallback. An unready or withdrawn cut restores ordinary view visibility.
Only main-eye deferred color and its represented prepass phases participate in
the compact cut. Shadow and reflection views keep their own eligibility.

- [driver.rs](driver.rs) attaches current roots, manages eye owners, and joins game-world selection with render-world submission.
- [canonical.rs](canonical.rs) assigns stable canonical slab row addresses for a complete current root.
- [source.rs](source.rs) derives whole-slab stock ranges for source coverage and cut recovery.
- [models.rs](models.rs) owns shared resident forest model allocations and checks prepared draw viability.
- [promotion.rs](promotion.rs) stages wider cuts while incumbent and new stock coverage remain drawable.
- [projection.rs](projection.rs) projects only positively submitted main-eye cuts into ordinary streaming residuals.
- [mirror.rs](mirror.rs) applies scoped reflected choices and optics checks to the linked water mirror.
- [directional.rs](directional.rs) selects whole caster groups per directional recipient. [Directional consumers](directional/README.md).
- [cpu_receipt.rs](cpu_receipt.rs) observes CPU culling and rendering work for admitted cuts.
- [grazing.rs](grazing.rs) runs a brief stock comparison for a complete grazing color cut.

The Game and Editor nominate the same cut over checked tier plans. Editor
lookups authenticate the editable rows by stable ID, current pose and exact
physical batch ownership. A product remains eligible only while the current
source sequence and its mesh backing are live. View demand can change while a
valid mesh stays resident. [Regional product ownership](../../forest_tier_startup/README.md)
