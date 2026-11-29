# Forest tier preparation

[forest_tier_startup.rs](../forest_tier_startup.rs) owns the background tier request lifecycle for a selected room. It accepts results against the current mounting authority and shares matching slabs from [forest startup](../forest_startup.rs) via the packet store.

- [requests.rs](requests.rs) admits scoped tier windows and schedules bounded work. A complete mounted window reuses the visual cooker's authenticated slabs and tier records directly, including verified slabs carried over from earlier windows. An incomplete or stale mounted window goes through private reconciliation, which substitutes admissible descendants for a tier over the authored row grant. One early mounted closure can join while the rolling worker is busy. The rolling owner takes over the same nodes when its authenticated records arrive.
- [cook.rs](cook.rs) assembles authenticated CPU tier plans and slabs using the cooker.
- [regional.rs](regional.rs) streams standalone canopy catalogues and shadow meshes under the shared memory budget. The catalogue checks the current packed page fingerprints and authenticates whole non-marker base cohorts before stock pages publish. An early-pinned canopy submission identifies its live mesh allocation, main eye, light and C3 projection. The game can query the submitted cohorts for the same room and pose. Nearer cascades and secondary views keep their independent stock demand. Page admission and retirement update the physical stock roster independently of the logical cohort proof.
  Host pressure can release upload payloads while their GPU mesh stays resident. Current stock coverage claims protect their qualified canopy offers from ordinary GPU pressure. Withdrawal restores any live stock casters before extraction and returns uncovered cohorts to ordinary demand.
- [canopy.rs](canopy.rs) reuses prewarmed canopy products and fits missing regions from current mounted or private tiers when the standalone catalogue is unavailable. Fitted outcomes are verified and written through the private store.
- [visual.rs](visual.rs) prepares regional color meshes from the checked tier
  roster. Workers use shipped products or a private content-addressed cache and
  build misses against the same source. Source generations govern publication.
  A mounted [visual catalogue](visual/catalogue.rs) can start nearby eligible
  cooked products before the rolling tier window arrives. Early acquisition
  requests the exact mounted closure through the tier owner. Coverage starts
  after canonical membership and physical bindings are confirmed.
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

- [visual/retention.rs](visual/retention.rs) acquires dormant coarse products
  from the same catalogue and worker pool using spare admission after live room
  coverage. The production
  working set uses the coarse exit distance plus two cells and updates after a
  quarter-cell translation. Whole-worldspace acquisition is an explicit
  experiment mode. Both keep pressure reclamation and view coverage under their
  usual owners. Dormant meshes share the neutral forest material and acquire no
  canonical packet, model page or draw alias solely for retention.
  Set `MUNDUS_VISUAL_PREDICTION=1` to measure advisory coarse acquisition.
  This control uses recent eye translation and observed upload latency to
  admit a newly eligible mesh from the same spare allowance as Wider
  retention. It leaves canonical requests and render coverage with the
  ordinary owners. The `mundus_viewer::forest_visual_prediction=debug`
  target records admission gates, readiness, first current demand, and withdrawal.

`coarse_visual_retention` enables diagnostics for matched policy controls.
`mundus_viewer::forest_coarse_retention=info` produces matched sample, dependency,
and activity records joined by sample number and room. `geometry_bytes` is the
logical resident lease size. `slot_bytes` is the allocated vertex and index
range size. Referenced backing counts each distinct live physical buffer once,
including buffers shared with stock. Exclusive backing counts buffers whose
individual mesh can release them. Shared broker totals and model storage cover
all owners. The CPU record estimate counts the coarse records and unique draw
lists. Canonical lead counts, material binding presence, prepared model rows and
model pose bytes expose dependent work. Costs for archetype storage, shared
material slabs, render pipelines, and other canonical owners remain visible in
matched process and broker totals. The staging high-water mark tracks the coarse
worker, upload and fence reservations. Allocator slot high-water uses periodic
samples. Compare controls with identical rendered cuts and resource owners.

[Forest discovery](../forest_discovery/README.md) supplies demand. [Forest views](../forest_view/README.md) decide whether to consume prepared products.
