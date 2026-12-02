# Resource residency and streaming

## Ownership and admission

The application memory pool admits GPU backing and host working memory separately and accounts for combined physical cost on unified memory. Owners retain leases through preparation, confirmed residency and queue-fenced retirement. Reuse keeps the existing lease and physical identity. The configurable streaming cap is a diagnostic control over reclaimable and ordinary streaming backing. Active stock shadow attachments count toward device usage as pinned reservations. A dormant attachment becomes reclaimable on the same lease. [Memory source](../crates/mundus-viewer/src/memory/README.md)

| Owner | Admission unit | Reuse and reclamation |
| --- | --- | --- |
| Mesh geometry | Exact asset and LOD in managed mesh slabs, plus staging and applicable CPU sidecars | Keep valid dormant tiers. Match request generation before binding. Reclaim lower-priority dormant tiers before replacing coverage. |
| Textures | Exact asset, format and resident mip tail | Keep valid tails bound to installed materials across view changes. A finer tail already contains the coarser requested levels. Unowned tails can enter unbound standby. Release dormant tails under shared pressure and retire their lease after queue completion. |
| Terrain | Sample image backing for near and overview tiles | Publish a balanced near cut before revealing placements. Keep valid withdrawn tiles while headroom permits. Terrain edits and GPU recovery invalidate affected generations. |
| Static model and HLOD | Exact shared instance page buffer and separately admitted forest projection data | Share page storage across views. Trim eligible pages outside the current and attempted cuts. Use stock instances when the exact batched backing cannot be admitted. |
| Vegetation | Shared field, chunk and mask/height buffers plus per-view buffers | Reuse source descriptors across views. Preserve current source edits. Dormant backing enters shared pressure reclamation. |
| Shadows | Stock depth arrays, restored C2/C3 arrays and live caster arena buffers and alpha mips | Retain compatible stock backing across view demand changes. Retire restored C2 before C3. Stock submission supplies coverage while optional backing is unavailable. |
| Reflections | Planar target, opaque exports, temporal history, compact donor and target backing | Share existing scene resources. Park optional view backing and reuse valid descriptors. Release withdrawn resources through the submitting queue. |

## Streaming and presentation

Ready placement pages, mesh jobs, texture reads, and near terrain jobs share
main-world CPU publication credit across Update and PostUpdate. It uses the
largest configured mesh, placement, or terrain CPU allowance as the total.
Owners keep their own dependency, I/O, upload, and memory limits. Measured
handoff time informs the next admission and an overrun uses future credit.
The longest-deferred ready owner gets first use of the next available credit.
Placement publication charges the deferred command that applies the page.
Required terrain coverage can publish before motion and charges the work it
performs first. Stale texture and terrain results drain to release reservations.
The budget does not split a single page or allocation, and render-world
publication, fence retirement, and non-publication work have separate costs.

The current and attempted camera cuts determine packed placement demand. The cut includes supported secondary views and offscreen shadow casters. Offline export and certified mass restore can explicitly request the complete caster domain. Ordinary placement reads and preparation hold bounded grants. Stale results lose their publication authority even when their worker finishes later.

The ordinary editor uses the same page scheduler and renderer confirmation. The editable scene retains its original placement order and owns the source rows. Workers snapshot only the admitted authored page. An edit refits its page bounds and updates the existing grouped draw. [Viewport picks](../crates/mundus-viewer/src/editor/viewport_pick/README.md) validate the publication that supplied the rendered row. Cooked products and packed shadow and ray certificates still use their authenticated packed sources.

Mesh reads and decodes can continue while prior uploads await render acknowledgment. Texture streaming has separate read and acknowledgment windows. When a cold main-view cut needs memory, the mesh scheduler protects a group of exact pending coarse tiers. The available preparation slots and shared GPU and host limits bound the group. Each actual read admits its own staging and backing charges. Lost demand, standby reuse and successful admission remove the corresponding claim. The shared policy retains inter-owner coverage arbitration and queue-fenced reclamation.

Publication checks the exact generation and renderer identity. Draw selection continues to apply the relevant view and asset policy when additional LODs or mips are resident. Published spatial detail and explicitly prefetched shadow tiers keep their current view roles while needed. Both use the same mesh account as other resident tiers. They can reuse an existing confirmed handle without a new reservation and withdraw valid displaced tiers into common dormant storage.

Regional visual forest meshes use the shared geometry account for construction,
uploads and resident allocator slices. A content key allows backing reuse
after a camera change or a verified Undo. Only the current source request and
a confirmed mesh allocation can authorize a main-view cut. Pressure can revoke
that backing independently of its cache validity. The managed owner considers
selected backing after dormant and wanted backing, and favors coarse coverage
within each group. Packed placement-page publication can update a cut's stock
roster while retaining the same regional backing. Confirmed source standby
continues to provide stock recovery for scoped streaming projections. [Forest tier preparation](../crates/mundus-viewer/src/forest_tier_startup/README.md)

Private placement packs keep independently addressable canonical and effective keys. For identical cold payloads both entries reference one physical packed range. An override can replace the effective entry in a later transaction without rewriting the canonical payload.

## Specialized ownership

The shared broker covers the live shadow producer's caster buffers and alpha mip tails. The optional producer owns a locally bounded D32 atlas and releases it with its confirmed backing when the producer withdraws. Far grass owns fixed draw support and separately admits reclaimable source and view data. The editor retains its authored CPU scene and uses the disk forest product builder. Its active draw pages use the shared residency broker.

## Residency diagnostics

Match the view and submitted work when comparing residency. Use Coastal Highlands for startup and the Expanded scene to exercise a larger set of distinct cooked assets. Use holds, turns, repeated visits and pressure stages as appropriate to the path under test. Inspect queue latency, read and upload bytes, exact reuse, bound detail and retirement through recovery. Cross-check safe fallback and actual release of backing under pressure. The `GPU ready` log identifies room and view readiness. The startup coverage probe provides separate readbacks for coarse and target detail. [Workloads](benchmarks.md) · [Measurement](performance.md)

## Material witness

The material witness checks the ordinary draw of one opaque placement in the packed Expanded Coastal corpus. It resolves the placement through its cooked page. The renderer verifies the queued main-view mesh and tangent layout, the material instance, and the three prepared texture view and sampler bindings.

Set `MUNDUS_C3_RECEIVER_FIXTURE` to the [receiver fixture](../tools/fixtures/coastal-v8-material-witness.json). Use the expanded pack and a Coastal viewer configuration with `profiling.startup_coverage` enabled. Run the terrain-flight route with `--flight-profile valley-still` and `--resolution 1280x720`. Clear the fixture environment variable before running other routes.

A complete run writes `startup-target.png` and `startup_coverage.json`. The `material_witness` entry identifies the placement, draw, material and mesh. Its three texture entries must have distinct GPU image IDs, sufficient resident mips, and both `cpu_matches` and `render_matches` set. The scoped generation must match the ready `target_capture` receipt for the screenshot.

The fixture waits for nearby terrain and the named draw. Use the full startup coverage probe and representative traversal to assess wider readiness and persistence.
