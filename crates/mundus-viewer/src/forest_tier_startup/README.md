# Forest tier preparation

[forest_tier_startup.rs](../forest_tier_startup.rs) acquires immutable tier windows from the Game's sealed preprocessing inventory. It accepts results against the selected room's mounted authority and reuses matching retained slabs.

- [requests.rs](requests.rs) admits scoped tier windows, following the inventory's prepared descendant choices when a tier exceeded the authored row grant. An early read can join the rolling window without invalidating its shared records.
- [cook.rs](cook.rs) reconciles the Editor's current tier windows against live source edits with the shared cooker.
- [regional.rs](regional.rs) acquires the sealed standalone C3 canopy catalogue and selected shadow meshes under the shared memory budget. An early-pinned canopy submission identifies its live mesh allocation, main eye, light and C3 projection. Nearer cascades and secondary views keep independent stock demand. Page admission and retirement update the physical stock roster.
  An Editor catalogue replacement can retain a ready mesh with the same authenticated product identity. Pending and failed reads are scoped to the store snapshot that supplied their physical locations.
  Completed reads become available for host reclamation even while no view can use their canopy.
  Host pressure can release upload payloads while their GPU mesh stays resident. Current stock coverage claims protect qualified offers from ordinary GPU pressure. Withdrawal restores live stock casters before extraction and returns uncovered cohorts to ordinary demand.
  At startup, a branch that cannot acquire its regional mesh can use eligible descendants and stock. The initial frame still waits for the ordinary placement and shadow readiness of the resulting cut.
- [visual.rs](visual.rs) acquires sealed regional color products for Game and uses the shared cooker to regenerate Editor changes. The prepared [visual catalogue](visual/catalogue.rs) can start eligible products before the rolling tier window arrives. Coverage starts after canonical membership and physical bindings are confirmed.
  If memory cannot admit the optional early catalogue index, startup can use ordinary coverage while still requiring physical receipts for regional targets admitted through the canonical window. The catalogue retries after the initial frame.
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
