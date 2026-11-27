# Forest tier preparation

[forest_tier_startup.rs](../forest_tier_startup.rs) owns the background tier request lifecycle for a selected room. It accepts results against the current mounting authority and shares matching slabs from [forest startup](../forest_startup.rs) via the packet store.

- [requests.rs](requests.rs) admits scoped tier windows and schedules bounded work. Runtime admission verifies the canonical slabs once, substitutes admissible descendants for a tier over the authored row grant, and publishes the other roots from the same window.
- [cook.rs](cook.rs) assembles authenticated CPU tier plans and slabs using the cooker.
- [regional.rs](regional.rs) streams standalone canopy catalogues and shadow meshes under the shared memory budget. Current C3 receivers drive selection. Packed page admission and retirement update the stock ownership roster by page. Host pressure can release upload payloads while their GPU mesh stays resident. GPU pressure withdraws regional backing before extraction can pin it, allowing the same-frame stock repair to restore coverage.
- [canopy.rs](canopy.rs) reuses prewarmed canopy products and fits missing regions from published tiers when the standalone catalogue is unavailable.
- [visual.rs](visual.rs) prepares regional color meshes from the checked tier
  roster. Workers use shipped products or a private content-addressed cache and
  build misses against the same source. Source generations govern publication.
  The ordinary mesh allocator confirms slices before a product can be offered for
  a render cut. Valid backing can survive view changes and be reauthorized after
  Undo, including reuse when memory admission would reject a new allocation.
  Under managed pressure, dormant backing is reclaimed before requested or
  selected backing. Within each group, the cheapest regional tier has
  retention priority. Reclamation revokes coverage eligibility and retires
  reservations after the last render reference and the submission fence.
  For native allocator pressure, the stock texture and mesh owners have first
  access to reclamation. The visual owner can then quote exclusive slabs from
  an inactive mesh and recheck their backing before requesting retirement.

[Forest discovery](../forest_discovery/README.md) supplies demand. [Forest views](../forest_view/README.md) decide whether to consume prepared products.
