# Mundus bevy-grass fork

This tree is the GEMI/bevy-grass 0.20.6 source distribution at
`6e93deb85e623bcbd2b0212ba11e22c893f4446b`. Upstream source and assets remain MIT.
Mundus supplies authored field seeds through `GrassFieldOverrides::seed` and can
freeze the blade clock for deterministic capture. Its 20-byte instance layout
stores a full field index, removing the upstream 256-entry cap while maintaining
the other packing precision. The field, chunk and scene tables admit data up to
the device's storage binding limit and report any fields that do not fit.
Placement, wind, visibility, shadows and distance LOD come from bevy-grass.

Each view generates grass only for its Bevy render layers. Directional grass
shadow draws use the owning view's Bevy light views. The upstream grass culling
margin and deferred sun direction use one scene-wide sun, which limits
grass-caster culling accuracy when two visible rooms have different suns.

[Upstream revision](https://github.com/GEMI/bevy-grass/tree/6e93deb85e623bcbd2b0212ba11e22c893f4446b)
