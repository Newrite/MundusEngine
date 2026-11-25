# Planar reflection

[water.rs](../water.rs) owns one horizontal plane per main eye and the linked mirror target. The ordinary water receiver samples an opaque export written earlier in the same render graph. Old targets retire after extraction and GPU asset removal.

- [view_lods.rs](view_lods.rs) publishes prepared geometry LOD choices for the mirror and revokes obsolete assets.
- [cache.rs](cache.rs) reads the compact donor recipe and prepares a disk-backed donor for the configured placement group.
- [compact.rs](compact.rs) owns compact donor eligibility and sun inputs for the main eye. SSR and probe fallback live in the water shader. [Compact donor upload](compact/README.md).
