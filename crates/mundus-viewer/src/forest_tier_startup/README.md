# Forest tier preparation

[forest_tier_startup.rs](../forest_tier_startup.rs) owns the background tier request lifecycle for a selected room. It accepts results against the current mounting authority and shares matching slabs from [forest startup](../forest_startup.rs) via the packet store.

- [requests.rs](requests.rs) admits scoped tier windows and schedules bounded work.
- [cook.rs](cook.rs) assembles authenticated CPU tier plans and slabs using the cooker.
- [canopy.rs](canopy.rs) reuses prewarmed canopy products and fits missing regions from published tiers under a separate work grant.

[Forest discovery](../forest_discovery/README.md) supplies demand. [Forest views](../forest_view/README.md) decide whether to consume prepared products.
