# Forest tier preparation

[forest_tier_startup.rs](../forest_tier_startup.rs) owns the background tier request lifecycle for a selected room. It accepts results against the current mounting authority and shares matching slabs from [forest startup](../forest_startup.rs) via the packet store.

- [requests.rs](requests.rs) admits scoped tier windows and schedules bounded work. Runtime admission verifies the canonical slabs once, substitutes admissible descendants for a tier over the authored row grant, and publishes the other roots from the same window.
- [cook.rs](cook.rs) assembles authenticated CPU tier plans and slabs using the cooker.
- [regional.rs](regional.rs) streams standalone canopy catalogues and shadow meshes under the shared memory budget. The catalogue checks the current packed page fingerprints and authenticates whole non-marker base cohorts before stock pages publish. An early-pinned canopy submission identifies its live mesh allocation, main eye, light and C3 projection. The game can query the submitted cohorts for the same room and pose. Nearer cascades and secondary views keep their independent stock demand. Page admission and retirement update the physical stock roster independently of the logical cohort proof.
  Host pressure can release upload payloads while their GPU mesh stays resident. Current stock coverage claims protect their qualified canopy offers from ordinary GPU pressure. Withdrawal restores any live stock casters before extraction and returns uncovered cohorts to ordinary demand.
- [canopy.rs](canopy.rs) reuses prewarmed canopy products and fits missing regions from published tiers when the standalone catalogue is unavailable.
- [visual.rs](visual.rs) prepares regional color meshes from the checked tier
  roster. Workers use shipped products or a private content-addressed cache and
  build misses against the same source. Source generations govern publication.
  A mounted [visual catalogue](visual/catalogue.rs) can start nearby eligible
  cooked products before the canonical tier window arrives. Early acquisition
  requests that same window through the tier owner. Coverage starts after
  canonical membership and physical bindings are confirmed.
  The ordinary mesh allocator confirms slices before a product can be offered for
  a render cut. Valid backing can survive view changes and be reauthorized after
  Undo, including reuse when memory admission would reject a new allocation.
  Managed pressure reclaims dormant backing before requested or selected
  backing. Coarse 1024 m backing has retention priority within each group.
  Pending optional uploads can drain before resident backing is withdrawn.
  Reclamation revokes coverage eligibility and retires reservations after the
  last render reference and the submission fence. A denied worker records
  the GPU and peak host bytes for later admission so a blocked request can
  wait without rereading or rebuilding its product. Main-world worker polling
  and asset publication share the regional preparation allowance.
  For native allocator pressure, the stock texture and mesh owners have first
  access to reclamation. The visual owner can then quote exclusive slabs from
  an inactive mesh and recheck their backing before requesting retirement.

[Forest discovery](../forest_discovery/README.md) supplies demand. [Forest views](../forest_view/README.md) decide whether to consume prepared products.
