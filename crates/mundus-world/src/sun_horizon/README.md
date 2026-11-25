# Remote sun horizon

[bake.rs](bake.rs) enumerates checked coarse and fine terrain, overview stitch variants and scene caster envelopes from the ordered packed source stack. [project.rs](project.rs) projects conservative upper exit heights onto the two sun-facing cell sides.

[The certificate](../sun_horizon.rs) is tied to a terrain cell, sun direction, and immutable source stamp. A missing certificate gives no proof of remote sunlight. Local obstruction and certificate eligibility belong to the viewer.
