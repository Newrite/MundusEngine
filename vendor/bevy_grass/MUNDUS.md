# Mundus bevy-grass fork

This tree is the GEMI/bevy-grass 0.20.6 source distribution at
`6e93deb85e623bcbd2b0212ba11e22c893f4446b`. Upstream source and assets remain MIT.
Mundus supplies authored field seeds through `GrassFieldOverrides::seed` and can
freeze the blade clock for deterministic capture. Its 20-byte instance layout
stores a full field index, removing the upstream 256-entry cap while maintaining
the other packing precision. The field, chunk and scene tables admit data up to
the device's storage binding limit and report any fields that do not fit.
Placement, wind, visibility, shadows and distance LOD come from bevy-grass.

[Field rebuilds](src/fields.rs) size the output before writing. Unchanged
fields reuse encoded rows and changed fields write directly into the new
table. The render world can still hold the previous snapshot, so published
fields, slots and images have shared ownership. Temporary planning data lives
only for the rebuild.

Each view generates grass only for its Bevy render layers. Directional grass
shadow draws use the owning view's Bevy light views. The upstream grass culling
margin and deferred sun direction use one scene-wide sun, which limits
grass-caster culling accuracy when two visible rooms have different suns.

[Upstream revision](https://github.com/GEMI/bevy-grass/tree/6e93deb85e623bcbd2b0212ba11e22c893f4446b)

## Local grass visibility for ray queries

Add `GrassDisjointnessPlugin { owner_budget, owner_snapshot }` alongside `GrassPlugin` to enable the optional render-world `GrassDisjointness` system parameter. The budget is wall time per extraction for matching loaded owner identities and ground maps to the field table. The query takes its own deadline.

The viewer enables producer revisions with `ray_irradiance.grass_owner_snapshot` (default false). With this option, each successful full table build records the entity and Bevy change ticks of its grass field, global transform and optional overrides in main-world slot order. Rebuilding identical GPU rows refreshes the CPU evidence. Access-only uploads keep their existing geometry revisions. Extraction compares each live owner with the revisions read by the producer. Removal of overrides, a late edit or a new owner requires another successful join. Bevy's periodic change-tick scan invalidates the snapshot until the producer reads the owners again. The proof holds no asset handles, blades or texture copies.

In `RenderGraph`, after `GrassGeneration` and before the camera driver, call `certified_disjoint(min, max, deadline)` for the current finite world-space domain. A receipt covers that domain in its originating render world and submission. Use `is_current` immediately before publication and sampling. Requery on each new submission, including during a multi-frame trace. The caller must independently confirm its terrain cut, space, root, revision, crossing and pending edits and withdraw affected history. The receipt concerns blade geometry for the two local ray segments. Water, other casters, terrain radiance and remote sun visibility retain their own tests.

The check requires complete field tables, current uploads, fresh indirect generations and every camera's prepared packing window. It includes all owners regardless of layer, visibility, density, ground holes or camera radius. It permits plain blades with bounded bend, trample, physical width, flutter and the current color/prepass pixel widening. Droop, folds, heads, pending map edits, invalid projections, missing views and exhausted time return unknown. The XZ test is conservative along the full vertical domain. A nearby field or a secondary camera packing window can prevent clearance even when it generates no blades.
