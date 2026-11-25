# Live forest cuts

[runtime.rs](../runtime.rs) combines model and source-range proofs for one eye. The shared model bank supplies geometry across consumers. The main eye, mirror, and each directional group independently own their coverage selection and submission receipts.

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
