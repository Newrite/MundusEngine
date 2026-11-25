# Authored data and fixture mounts

A mount root contains logical VFS keys such as `world/portal-lab/index.json` and `settings/*.json`. The world index key is shared across fixture worlds. Mount the intended world source, then its overrides. The cooker validates records and publishes derived products into a separate destination. [World formats](../crates/mundus-world/README.md) · [Cooker](../crates/mundus-cook/README.md)

| Directories | Purpose |
| --- | --- |
| `portal-lab` and `portal-lab-{mesh,texture}-sources` | Two-room traversal and editing fixture. Adjacent JSON and PNG sources produce the shipped mesh and mip payloads. |
| `alpha-lab`, `alpha-lab-texture-sources` | Masked lattice and blended panels at different depths. A spawn capture shows holes, ordering and blending. |
| `rtgi-wall`, `scene-probe`, `volumetric-fog-lab`, `volumetric-spot-lab` | Witness scenes for indirect lighting, reflection, fog and local spotlights. [Lighting verification](../docs/lighting/README.md) |
| `exterior-stress-mesh-sources` | Source for the animated branch in the exterior stress corpus. |
| `coastal-forest`, `coastal-forest-canopy`, `coastal-forest-lods`, `coastal-forest-tiers` | Node and tier descriptions, canopy and far-view policies used by the Coastal generator or mounted for specific tests. Some supply alternative values for the same VFS key. |
| `coastal-lod-categories`, `coastal-packed-placements` | LOD categories and packed-placement startup policy for Coastal worlds. |
| `viewer-quality` | Built-in lighting preset catalog, also usable as a VFS mount. |

A cooked loose directory and a pack can represent the same world. Use a fresh destination for loose output. Source converters run through `mundus-cook mesh` and `mundus-cook texture`. Generated corpora, editor layers and derived packs belong under `local-data/`. [Build and run](../README.md) · [Larger workloads](../docs/benchmarks.md)
