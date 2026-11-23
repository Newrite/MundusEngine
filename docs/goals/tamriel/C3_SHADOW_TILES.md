# World-anchored C3 shadow tiles

The current pilot keeps the first three cascades and the exact stock C3 path as the reference. The candidate for rigid far shadows is a world-anchored grid in the plane perpendicular to the sun. Each tile has a fixed texel grid. Camera movement requests and retires tiles without changing the producing projection of retained tiles. Reuse requires a complete caster column and a current source revision. The initial code provides the conservative coverage calculation and a headless replay. It leaves the stock sampler and pass untouched.

## Why this candidate

| Method | Evidence and decision |
|---|---|
| Full C3 on every refresh | The earlier fixed-valley passes measured 12.673 ms median with original indices and 11.167 ms with paired geometry. The historical `89a6dfd` moving turn measured 31.315 ms C3. A single such update exceeds the lighting package's 6 ms update-frame ceiling, before other lighting work. [Fixed-valley readbacks and timings](../../../artifacts/rtgi-120/fixed-c3-placement-proof/DEPTH.md) · [Moving pass evidence](../../../artifacts/rtgi-120/archived-pass-cohorts.json) |
| Whole-layer guard and copy | In the 3,310 moving rows of the archived control, every stock C3 matrix changed and 437 rows passed the provisional geometry and observed-publication gates. Static silhouette validity on those rows remains open. One private D32 layer and its nominal per-frame copy both account for 16 MiB, and every miss still requires the full refresh. [Guard audit and source contracts](C3_SHADOW_CACHE_PLAN.md) |
| Terrain horizon alone | At the prior native DLAA return, crowns and trunks accounted for 98.87% of measured effective rigid triangle inputs. The terrain input upper bound was 42,960 triangles and its GPU contribution was unmeasured. Terrain visibility remains essential at low sun. [Terrain attribution](C3_SHADOW_CACHE_PLAN.md#reverse-order-native-dlaa-check) |
| Sun-aligned tiles and shadow-specific geometry | Smaller refresh units can retain the stable footprint under translation. Dense tiles can still be expensive. Author-specific canopy shadow geometry must preserve alpha holes, cutoff, coverage mips and culling at the selected texel pitch. Opaque trunks get an independent representation with a projected silhouette error bound. Native job cost, cache churn and receiver quality determine viability. [Epic page caching and non-Nanite constraints](https://dev.epicgames.com/documentation/en-us/unreal-engine/virtual-shadow-maps-in-unreal-engine) · [Guerrilla shadow casting meshes](https://media.gdcvault.com/gdc2018/presentations/gilbert_sanders_between_tech_and.pdf) |

World-stable XY snapping incorporates the texel alignment principle of stable CSMs. The tile basis and pitch belong to the producing light generation. View origin and rotation affect demand. World-space depth remains as a separate producing interval so a change in a view's near/far projection has no effect on the tile's stored depths. [Microsoft CSM texel snapping](https://learn.microsoft.com/en-us/windows/win32/dxtecharts/cascaded-shadow-maps) · [Flax retained directional tile matrices](https://github.com/FlaxEngine/FlaxEngine/blob/533d9332f34a98f1e858203cfca390ac94538c45/Source/Engine/Renderer/Lighting/ShadowsPass.cpp#L1068-L1210)

On the lighting integration base `ea9f33d`, the fixed-valley C2 pass alone reached 5.66–5.83 ms p95. C0 and C1 were approximately 0.003 and 0.26 ms p95. C2 is the next consumer for the same world-space producer, with a separate texel and coverage check. These numbers cover direct sun draw passes on the measured valley view. [Integration cascade ledger](../../../artifacts/lighting/integration-base/c3/native-sun-cascade-cost.json)

## Coverage and publication

1. Project the current receiver volume, including the C2 overlap, into the sun's fixed light frame. Expand it for filter taps, depth and normal bias, jitter and coordinate error before intersecting the tile grid. The first implementation uses a conservative rectangle and enumerates it in row-major order within a caller-supplied limit. Casters use world bounds projected in the same frame. They can contribute from any distance up-sun.
2. Source columns must come from authoritative world and placement-page ownership. Current `CascadesVisibleEntities` and `queue_shadows` describe the camera's current shadow phase. Use the `PlacementPages` index and streamed revisions to request off-camera contributors. Each completed tile must certify the full relevant producing interval, including source/effective meshes, pose, silhouette material and sampled mip generation. A camera-rebind or transient render LOD is a poor static identity. A fixed shadow-specific tier must meet the texel error limit and have its own measured residency cost.
3. Apply placement edits, grounding changes and removals to both old and new projected bounds. Apply a silhouette publication to every affected owner. Keep source generation, exact sun basis, producing transform, tile coordinate, texel pitch, depth interval and device/atlas generation together. A missing or uncertain source invalidates coverage. A sun change requires a new generation. Each receiver domain, including portals or reflected views, has an independent coverage decision.
4. A production job queue must reserve bounded staging bytes and admit measured work within the remaining lighting budget. Large jobs need smaller independently submitted caster groups writing into a staging tile. Publish only once all required groups finish under the same inputs. Reassess the geometry representation if one group exceeds the budget. Measure cold and worst-case turns, visible misses, oldest requested debt, invalidation fan-out, resident bytes, copy/resolve, sampling and overlay separately. A tile-count limit controls working set. GPU admission requires conservative cost bounds for jobs.
5. Keep streamed terrain and dynamic, wind, skinned or uncertified casters in the valid raster path initially. A separate terrain visibility producer can reuse the near/far split principle of the streaming terrain work. Mundus currently has a packed, input-stamped remote horizon used by irradiance. Direct terrain visibility needs current near terrain, an accepted remote field, and edit invalidation. Validate the exact 5° ridge intersection and the separate forest trunk, then combine visibility per tap before filtering. Missing tiles use the current valid fallback. Budget failures during fallback remain visible in the report. [Streaming terrain shadows study](https://www.cs.cit.tum.de/en/cg/research/publications/2015/high-quality-shadows-for-streaming-terrain-rendering/) · [Mundus packed horizon](../../../crates/mundus-world/src/sun_horizon.rs)

## Reproduce the geometry check

From a checkout containing the archive, run the standalone Rust tests and example. Both use the standard library and work without the GPU:

```powershell
$tests = Join-Path $env:TEMP 'mundus-c3-tile-tests.exe'
rustc --edition 2024 --test crates/mundus-viewer/src/render/shadow_lod/tile_coverage.rs -o $tests
& $tests
$trace = Join-Path $env:TEMP 'mundus-c3-tile-footprint.exe'
rustc --edition 2024 -O crates/mundus-viewer/examples/c3_tile_footprint.rs -o $trace
& $trace artifacts/coastal-highlands/c3-post-lod-turn/A1/route/flight.csv
```

The test uses the archived 5° terrain first hit at 2.58 km up-sun and the actual opaque trunk triangle. The terrain ray starts 0.5 m above the sampled surface point. The replay reconstructs the archived 3440 × 1440 receiver projection with the 5,800 m last split, 20% overlap, 6.076171875 m pitch and 49.2288 m guard. The input flight CSV hash is `476dc0f8851e27cc984ef2213896aa5e17902a5fd6ec629607d0f0de789d5c0d`. [Archived light and receiver reconstruction](../../../artifacts/coastal-highlands/c3-post-lod-turn/actual-footprint-witness.json)

The 3,310 accepted moving rows give the following geometric demand. New tiles are measured against the preceding accepted moving row. Return is row 1958.

| Tile | Active tiles p50 / p95 / p99 / max | New tiles p50 / p95 / p99 / max | Return active / new | Peak active D32 |
|---|---:|---:|---:|---:|
| 64² | 462 / 506 / 520 / 551 | 0 / 14 / 24 / 404 | 494 / 404 | 8.61 MiB |
| 128² | 128 / 144 / 144 / 154 | 0 / 0 / 11 / 100 | 130 / 100 | 9.63 MiB |
| 256² | 36 / 45 / 45 / 48 | 0 / 0 / 5 / 26 | 35 / 26 | 12.00 MiB |

The 128² case is a starting point for measuring admission and caster work. The abrupt return requires 100 previously unrequested tiles relative to the last moving row, even though p95 geometric demand growth during traversal is zero. Retention, turn prefetch and a valid fallback need their own recovery measurements. The nominal bytes cover one receiver footprint. Actual cache hits and GPU times require source and material validity, staging, eviction and submitted tile and overlay work.

## Placement page coverage and admission

`PlacementPages::read` validates the immutable VFS catalog for one cooked space. Each storage descriptor carries its stable page address and its actual placement geometry AABB. Geometry can cross the 256 m storage-cell boundary. The replay projects the actual descriptor bounds into the tile grid. The inverse index includes every cooked page, including unloaded and off-camera pages, and conservatively includes the full light column. One catalog belongs to a world, sun and tile-pitch generation. C2 and C3 can demand the same grid with separate receiver footprints when the pitch meets both quality policies. Near cascades and terrain have their own producer roles.

The index caps tile-to-page links before admitting a column, and the replay independently caps its reverse alpha dependency links. A failed catalog build or cell replacement leaves coverage unknown. A query performs a tile lookup and returns its existing page list. Admission checks its pending count in constant time after the lookup. A cell move invalidates its old and new footprints, and a page retirement invalidates its generation of prepared draws. The texture stream publishes new allocation and mip generations on bind, upgrade and downgrade. Eviction withdraws the observed allocation. The consumer must recognize those changes before allowing a tile to be retained; an over-budget fan-out needs immediate fallback while its changes are applied in bounded steps.

The page acknowledgement requires its current catalog generation and request revision. A mask page also requires a confirmed alpha revision tied to its prepared material and mip coverage. The admission check uses a calibrated upper time bound and the caller's remaining GPU `Duration`. A successful check reserves staging bytes and charges the frame time. Missing calibration, incomplete caster coverage, frame time exhaustion and staging capacity leave work pending. A revoked job keeps its staging reservation until acknowledgement. Completion checks the current catalog and column again. The render owner still needs to tie the completion to the actual producing transform and atlas slot before sampling it.

The CPU replay reads the grounded pack through `Vfs` and `PlacementPages`. It consumes the archived page-ready and discard summaries and the streamed texture publication events. The page/texture trace comes from the independent `92135c7` flight on that pack. Its aggregate GPU-ready rows lack full per-tile draw and material receipts, so this replay keeps those collections pending and submits no work.

| Input | SHA-256 |
|---|---|
| Grounded pack `active.idx` | `500f373c0d615da0a9597efef217ea2592c4f1028777e391310f17c78047fa02` |
| `placement-pages.csv` | `0883a567cd5bf5dfaf78fad9744deb3c19234684ea37efc965d619d95052985e` |
| `route/textures.csv` | `1a478b04fd419a90ad699abeb34e375f63166e3fe02a98cfb64ad34c76a56774` |

```powershell
$pack = 'F:/MundusEngine/target/cooked-placement-pages/coastal-pack'
$run = 'F:/MundusEngine/artifacts/coastal-highlands/view-placement-demand/933c08c/flight-paged-20261122-033852869'
cargo run --release --locked --offline -p mundus-viewer --example c3_tile_pages -- $pack "$run/placement-pages.csv" "$run/route/textures.csv"
```

The replay read 1,480 cooked pages, including 1,134 mask-dependent pages. It indexed 2,894 tile-to-page and 5,287 alpha-to-page links. One local standalone run built that index in 1.83 ms, outside the frame path. The 130-tile return rectangle requested 1,424 distinct catalog pages across the full light columns. Its 72 nonempty columns remained pending for exact caster receipts. The 58 empty columns reached the calibration gate. Every required page had an aggregate ready observation at some point in the independent flight. Those observations cover the full flight and cannot establish simultaneous coverage at the return.

The archived stream produced 162 masked texture allocation or mip changes and 110,484 page withdrawals, counting each affected page per change. This fan-out supports testing fixed shadow-specific mip tails whose coverage matches the chosen pitch. Their bytes and build cost belong in the shadow ledger. The next native staging experiment needs the current stream's page draw receipts, exact alpha binding generations and an independent tile depth target. Measure source generation churn, tile staging time including material setup, and conservative GPU calibration by projected caster workload. The actual staging and sampling lifecycle remains a prerequisite for enabling the tiled path.

## Private stock-command staging fixture

`c3_tile_stage` builds a headless Bevy scene with two separately identified direct shadow casters. The rear rectangle is opaque. The nearer rectangle uses an 8² checker alpha texture and the stock material's 0.5 cutoff. Its ordinary directional cascade supplies an independent 256² D32 reference. A sibling view remaps the center 128² crop onto a separate depth attachment, leaving reverse-Z unchanged. The fixture requires both prepared stock draw functions and their exact direct ranges. It checks mesh and index allocations, pose bits, material mapping, and the physically sampled alpha view and sampler before admission.

The admitted fixture job encodes a two-draw positive pass and a one-draw opaque control into separate 128² D32 allocations. The renderer's regular shadow pass runs before this private comparison. The comparison checks every staged word against the readback crop of the independent stock attachment. It also requires a change when the masked draw is omitted and both foreground coverage and preserved opaque depth inside the card interior. The report records the allocation identifiers, physical draw counts, two raw timestamp pairs and device period. The timestamp interval covers each private draw pass. The staging reservation includes both private depth layers and all comparison and timestamp buffer bytes.

The caller supplies an estimated upper bound in microseconds for the two private fixture passes. Admission rejects bounds beyond 6,000 µs. The readback gate also checks elapsed GPU time against the estimate. This fixture can establish a staging cost for its controlled geometry. Production calibration requires measured cooked-page jobs and the rest of the attributable shadow work. The `--revoke-before-ack` run withdraws the masked page after encoding. It must show the same comparison results and a rejected completion. The normal run revalidates the projection, preparation and alpha generations at acknowledgement. Neither run changes a sampler binding.

```powershell
cargo run --release --locked --offline -p mundus-viewer --example c3_tile_stage -- positive.json 6000
cargo run --release --locked --offline -p mundus-viewer --example c3_tile_stage -- revoked.json 6000 --revoke-before-ack
```

The crop projection follows the fixture's stock view to provide a pixel-aligned oracle. The fixture uses the viewer's GPU instance preprocessing with direct drawing. Each prepared draw must match its actual input slot, the direct preprocessing work item, the shadow output allocation and the submitted instance range.

Native release 4ec5a4b passed both runs. The 16,384-word staged depth matched the independent stock crop exactly. The opaque-only control changed 648 words. The card interior contained 338 foreground samples and 338 preserved holes. The positive and negative-control passes issued two and one direct draws respectively. The normal completion was current. Revocation rejected the other completion.

## Shared static atlas and cooked caster payload

The atlas owns a bounded D32 texture array and its tile metadata. The catalog and atlas share the same world-aligned light grid and physical apron. Each private producing transform encloses the requested receiver interval and the conservative depth of every cooked page intersecting that light column. The activation table requires all guarded receiver tiles to be current and to cover the requested depth and filtering apron. A tile revoked after encoding remains private through GPU acknowledgement and is rejected at publication. A replaced slot stays reserved until the queue acknowledges its last receiver submission. C2 and C3 can request tables from the same atlas and catalog once the receiver error and terrain/dynamic composition gates are established.

The packed payload owner groups validated authored poses once per page by rigid geometry and the exact mask texture and cutoff. Tile jobs look up only the pages indexed in their own column. A prepared CPU packet fits a separate resident-byte limit and inherits its cooked descriptor revision. The renderer supplies the physical draw and alpha generations before the column can qualify for a tile job. Records without a certified static draw leave the column pending. A source edit without complete replacement coverage revokes the snapshot including empty columns. Fixed alpha inputs use VFS range validation and complete authored mip chains. This keeps them independent of camera texture rebinding.

```powershell
cargo run --release --locked --offline -p mundus-viewer --example c3_tile_payload -- F:/MundusEngine/target/cooked-placement-pages/coastal-pack
```

The archived C3 turn exercises 130 columns with 2,773 page references and 1,424 unique packets. The packets contain 460,523 rigid poses in 10,433 groups and occupy 13,478,892 bytes. All requested records had a rigid packet. Shared mask inputs used eight textures with 11,184,800 bytes of authored mips. The verified read sample had non-opaque alpha. The 18 referenced full-detail mesh payloads total 1,816,984 bytes. The smallest verified mesh read decoded 648 indices. A candidate 160-layer 134² array has 11,491,840 nominal D32 bytes. The pinned 8939753 native release replay prepared the packets in 482.409 ms with a slowest page of 1.077 ms. This is asynchronous work. Candidate per-tile workloads reached 26,066 instances and 484 groups at p95 before finer culling. The replay checked cold, CPU-only and revoked states and exposed zero GPU tiles.

The next staging gate needs physical page uploads and tighter per-tile caster bins from these packets. Measure render and update costs on the dense and empty columns before calibrating production admission. C2 quality still needs validation at its receiver pitch. Terrain horizon and the exact dynamic overlay remain on their existing paths. The viewer has no atlas receiver binding in this slice.

The replay also coalesces the indexed page spans by the exact mesh, alpha texture and cutoff. Across the turn the candidate draw groups fell from 23/484 to 11/17 at p50/p95. Each checked tile preserved the same span and instance counts. This reduces draw preparation work while preserving the candidates for GPU culling.

The exact catalog contains 79 nonempty rigid columns over the whole cooked space on the archived grid. The turn needs 72 of them and 58 empty columns. A certified-empty column carries a receiver table entry without a texture layer or clear pass. It becomes unknown on source revoke. An 80-layer 134² allocation is about 5.48 MiB of nominal D32 storage for this one grid. Prewarming the complete rigid grid is therefore practical to test during scene preparation. The costs of cooking, rasterizing and transitioning between sun grids still need native measurement.

## Packed caster compaction fixture

The compaction fixture selects the densest and an empty column of the archived turn from the complete placement catalog. It prepares only those columns' cooked poses. The compute pass tests outward-bounded rigid geometry against the tile's actual X/Y clip rows and retains candidates within the filter apron. Each merged draw key has an exclusive output range. Readback detects duplicate indices, escaped ranges and false discards. The separate CPU comparison projects all eight conservative corners in f64. The five-degree control also classifies retained candidates wholly outside the eye frustum that may reach the receiver footprint.

```powershell
cargo run --release --locked --offline -p mundus-viewer --example c3_tile_compact -- F:/MundusEngine/target/cooked-placement-pages/coastal-pack compaction.json
cargo run --release --locked --offline -p mundus-viewer --example c3_tile_compact -- F:/MundusEngine/target/cooked-placement-pages/coastal-pack compaction-5deg.json --five-degrees
```

CPU input verification found 46,018 candidates at the archived sun, including 29,956 covered bounds and 16,052 definitely outside. The five-degree column had 60,535 candidates, 46,702 covered bounds and 13,829 definitely outside. Of the covered five-degree candidates, 37,022 lay outside the eye and may reach the receiver footprint. The empty columns had no candidate poses. The fixture reports its own scratch allocation bytes and raw compute ticks.

Native release 8939753 retained 29,957 candidates in 13 draw groups at the archived sun and 46,703 in 15 groups at five degrees. The five-degree set included 37,023 off-camera candidates. Each dense run had one optional keep inside the conservative numerical guard, and both had zero false discards or escaped ranges. The raw compute intervals were 4.352 and 6.112 µs respectively.

The optional `--depth-proof` stage keeps the counts and compact pose indices on the GPU. It builds indexed-indirect draws from the compute-produced counts and renders into a private 134² D32 layer. The controls render the same packed geometry and authored alpha inputs with the full unculled pose ranges and with only opaque keys. The readback requires exact depth equality between the full and compacted passes, visible nonzero reference depth and a change under the opaque control. This compares the packed representation and its compaction. The separate Bevy stock crop fixture supplies the stock-command oracle for its own geometry.

Native release f1414d5 passed both packed raster runs with zero D32 differences. The opaque controls changed 10,230 words at the archived sun and 8,772 at five degrees. The full and compacted packed raster intervals were 3.912 and 2.738 ms at the archived sun and 5.246 and 4.295 ms at five degrees. These are dense individual tile intervals. The fixed-sun route needs a warm cache. Dense refresh jobs need a shorter proven geometry tier or a staged sequence before they can meet the shared frame update budget.

```powershell
cargo run --release --locked --offline -p mundus-viewer --example c3_tile_compact -- F:/MundusEngine/target/cooked-placement-pages/coastal-pack compacted-depth.json --depth-proof
cargo run --release --locked --offline -p mundus-viewer --example c3_tile_compact -- F:/MundusEngine/target/cooked-placement-pages/coastal-pack compacted-depth-5deg.json --five-degrees --depth-proof
```

## Receiver lookup

One receiver preflight writes a submission-scoped table of bounded size. The row-major entries hold each tile's exact producing matrix and depth-array layer, or a certified-empty entry. The WGPU lookup uses the world's signed light-grid coordinates and returns an explicit validity result. A point outside the rectangle or its producing depth interval must use the existing shadow path. The atlas retains sampled layers until completion of that queue submission.

```powershell
cargo run --release --locked --offline -p mundus-viewer --example c3_tile_lookup -- lookup.json
```

This control uses exact known depths in two physical layers and checks seven receiver points, including both sides of a seam, a certified-empty column and two invalid lookups. It also checks that a revoked catalog cannot produce another table. The live C2/C3 shader must combine the static and dynamic comparisons at common receiver taps before filtering. The fixed-sun pilot still needs matched per-view atlas bindings, stock terrain/dynamic-only census and end-to-end native quality and cost.

An opt-in PBR layout exists for a certified view. It carries the exact table, static atlas and a separate terrain/dynamic array whose layers use the stock light indices. The prototype derives the same four world-space tap positions from the directional cascade and combines a nearest reverse-Z comparison from each producing array before weighting. It keeps the complete stock depth binding for invalid taps and unavailable views. Only the hardware 2×2 policy for the selected sun and far cascades enters this hook. The viewer must publish the binding and certify the terrain/dynamic-only array before a runtime run can enter it.

The read-only stream visitor obtains the source from the exact current room and placement page identities. It matches cooked ordinals, authored pose bits, current mesh and material handles and every member of a batched draw. These are candidate ownership records. Raw render buffers, alpha allocations and the per-view pass still require verification before any stock draw can be removed. Opaque mesh tiers are eligible for displacement-budget trials. Masked geometry uses the unmodified authored index path until an independent coverage result qualifies a different tier.

## In-viewer caster arena warm-up

The optional `static_shadow_lod.cooked_upload` policy starts preparation from the viewer's actual exterior room and cooked placement snapshot. Camera motion, camera replacement and sun rotation preserve the world-space geometry allocation. A changed sun direction invalidates only the producing grid. Production tiles for a new direction require a separately rebuilt cook-page projection from the same immutable descriptors. A room or caster snapshot change retires the old physical allocation on its queue fence. A non-identity room, absent cooked snapshot, unsupported caster or capacity miss leaves that room on the stock path.

```json
{
  "texel_meters": 6.076171875,
  "tile_links": 65536,
  "packet_bytes": 33554432,
  "gpu_bytes": 67108864,
  "upload_write_bytes": 131072,
  "upload_write_bound_us": 75,
  "upload_in_flight_bytes": 524288,
  "upload_budget_us": 250
}
```

The render queue uploads each page's affine rows and conservative bounds into shared absolute ranges. Mesh buffers and full alpha mip chains are shared by source asset. Admission checks the measured upper CPU cost of the next write against the time left in the frame. Per-operation copy size and outstanding padded buffer capacity bound staging. Multiple writes may fit the same frame, while GPU queue lag holds that capacity until its callbacks signal. The cursor can pause between aligned buffer ranges or within a texture row. The arena becomes current after all writes finish. The configuration above supplies initial diagnostic values, whose measured CPU bound and queue pressure belong in the native warm-up record. Tile raster receipts and terrain/dynamic overlay costs have separate ownership.

The first composition pilot retains a complete stock array for per-point fallback. If a later fast path suppresses any stock draw, the overlay-only array cannot serve that role. That change needs whole-view certification for every participating material, geometry and receiver, or an independent complete stock result for the affected view. Fog, reflection, portal and unsupported-filter consumers continue to receive their complete stock depth.

## In-viewer private tile raster

The optional `raster` object under `static_shadow_lod.cooked_upload` enables private tile production on the exterior eye. It supplies `atlas_bytes`, `staging_bytes`, `update_budget_us`, `planning_budget_us` and the conservative fixed and per-index bounds `fixed_ns` and `ns_per_index`. The warmed arena, physical depth array and private scratch must fit `gpu_bytes` together. Tile preparation resolves a short list of per-key absolute pose spans. It never rebuilds or scans the entire pose arena per tile. Native compute compacts those spans and its counts feed indexed-indirect raster commands.

The producer admits work against remaining measured GPU duration and outstanding scratch. A dense span may cross frames. The first chunk clears reverse-Z depth to zero, and subsequent chunks load and update the same private layer with the same projection and material bindings. Raw timestamps cover compaction, argument transfers between passes and depth raster. Each chunk must meet its calibrated bound and complete on the queue before the next writes. The layer becomes resident only when every chunk has passed and all producing caster revisions still match. The logs identify admitted timings, exact rejected coordinates and resident layer count. The app still needs the certified terrain/dynamic producer and common-view receipt before attaching the new sampler. The cost of the current complete stock path remains part of any update frame where it still runs.

The packed `c3_tile_compact --depth-proof` fixture also partitions each draw's pose range across two depth passes, clears then loads a single layer, and compares the accumulated D32 words with the independent full-input raster. It retains the opaque-only negative control and records both chunk timestamps separately.

## Exterior-eye optical comparison

`exterior_shadows.hardware_2x2_main_eye` selects the four-tap hardware filter on the main eye. Use the same filter for the paired stock control. Opt in to comparison with `static_shadow_lod.cooked_upload.raster.receiver`. Its `overlay_bytes` and `table_bytes` reserve physical resources alongside the caster arena and depth atlas. `membership_budget_us`, `prepare_budget_us` and `overlay_budget_us` bound the separate CPU steps.

The receiver projects the prepared eye from the start of the C1-to-C2 transition through C3, including the actual temporal jitter, light bias and tap apron. It intersects the authored rigid projection, binds a table with no selected cascades, and replays overlay layers with the corresponding prepared stock transforms. Complete proven opaque groups can be omitted from the private replay. A group must match the cooked page, every ordered live instance and the current full-detail mesh and material. Alpha masks, unsupported draws and unproven groups remain in the overlay. Only a current replay of both layers can enable the table in command order before lighting. The complete stock map covers per-point misses and all other views or filters.

The native comparison can request a longer fixed valley hold with `MUNDUS_STATIC_SUN_OPTICAL_HOLD_SECONDS`. `MUNDUS_STATIC_SUN_OPTICAL_REVOKE=1` supplies an expired generation after the real binding preflight, leaving the table dormant for the same-build stock fallback control.

The opaque group ledger resumes through the newly prepared cooked pages within the membership CPU allowance. It compares every member's exact cooked ordinal and ordered local transform once, then keeps the pose digest and weak identities for that page and those rows. Page reassignment expires the old lease. The frame's prepared shadow phase looks up those receipts by physical entity and checks current world transform, full-detail mesh, material, pipeline, and instance range. Recheck admitted receipts before recording and again before arming the sampler. A stable page revision skips the membership scan. The cold scan logs its CPU and wall time, published groups, inspected records, and logical capacity. A cascade with zero physical exclusions declines the comparison before allocating or replaying the private overlay.

The early opaque C3 replacement warms only the authored mesh placements assigned to a group by the stock placement batch planner. Warm-up uses the cooked page records, room origin, configured spatial cell and byte ceiling, and the device's model capacity. Unbatched placements stay in the stock residual. Each prepared frame must still match every packed writer to a live stock omission. A smaller live page reservation, a culled group or a changed draw can therefore keep the full stock pass active.
