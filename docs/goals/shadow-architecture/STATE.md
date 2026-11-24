# Scalable Dynamic Shadow Architecture

The starting revision is `83225ee7` on `goal/engine-foundation`. [Goal and acceptance](GOAL.md)

## Work plan

1. Establish an uncached directional, point and spot baseline. Join actual submission timings to caster counts, resident geometry, receiver quality and CPU traversal. Exercise the original and expanded Coastal worlds, with a separate reciprocal mirror control.
2. Keep essential caster coverage independent of color refinement. Publish ordinary caster page groups before light visibility tests and reject groups through the existing hierarchy. Preserve off-screen casters, dynamic exceptions and existing forest replacement authority. Measure the discarded traversal and submitted work before adding any map reuse policy.
3. Use the same derived per-asset caster compiler in cooking, startup and asynchronous preparation. Reuse authored Asset LODs, material inputs and spatial HLOD products. Separate immutable geometry identity from each light and map generation. Own depth meshes and ready alternatives through shared memory admission and fenced retirement.
4. Select geometry for directional cascades, point faces and spot slices from light projection, receiver coverage and actual shadow resolution. Separate distant terrain from detailed caster shadows. Validate masked workload and visible receiver quality during movement, sun changes and edits.
5. Share compatible physical coverage across views. Keep static and dynamic dirty regions distinct and schedule updates within available frame time. Compare cold, warm, disabled and invalidated cache cases, including moving locals, animation, mods and the editor.

## Starting evidence

The ordinary Coastal recipe uses four cascades. The authored sun reaches 5,800 m. The west hold measured C2 at 1.157 m per texel and C3 at 6.076 m per texel. The recipe limits coarser forest substitutions to 0.5 texel and applies them only to main C3. The base recipe leaves planar capture and cooked shadow restore disabled. The original and expanded V8 packs used the same 3440×1440 Vulkan viewport, west view and pinned release code. [Receipts and raw pass rows](../../../artifacts/shadow-architecture/native-baseline-060254/)

| World | C0 p95 | C1 p95 | C2 p95 | C3 p95 | C3 ready static triangles | C3 StandardMaterial mask triangles |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Original | 0.003 ms | 0.048 ms | 5.762 ms | 12.985 ms | 84,887,918 | 44,697,336 |
| Expanded | 0.003 ms | 0.055 ms | 6.110 ms | 28.251 ms | 210,161,940 | 136,694,800 |

The table uses 216 and 40 confirmed timestamps per cascade. Workload counts are median ready static draw estimates over 28 and six diagnostic samples. Masked triangle counts describe geometry submitted through alpha test. Fragment overdraw still needs a separate measurement. [Reducer output](../../../artifacts/shadow-architecture/native-baseline-060254/shadow-baseline-summary.json)

The original C3 replaced 279,897 instances and streamed five intermediate shadow tiers at startup. The expanded C3 replaced 69,905 instances and requested no shadow tier. It still performed 330 ordinary mesh upgrades during the same eight-second hold. The shadow scheduler checks every demanded mesh's color LOD before admitting a shadow read, so unrelated detail can delay representation for an already covered caster. The first code change scopes this check to the caster's available geometry and retains shared coverage and ordinary grants. [Shadow scheduler](../../../crates/mundus-viewer/src/geometry/shadow.rs) · [Raw caster and transition rows](../../../artifacts/shadow-architecture/native-baseline-060254/)

The native repeat of `622628a5` confirmed that removing the readiness barrier alone leaves the expanded result unchanged. C3 took 28.299 ms p95, issued the same 210,161,940 ready static triangles and still published no shadow tier in the hold. Color refinements can fill the remaining ordinary preparation slots before the shadow scheduler runs. Move the existing bounded shadow admission after cold coverage and ahead of covered color detail. [Repeated native trace](../../../artifacts/shadow-architecture/covered-caster-prefetch/expanded/)

On `83f1f75a`, both packages published five shadow LOD1 streams in the ordinary release path. Expanded published its last tier at frame 430. From frame 432 through the end of the hold, C3 issued 85,116,004 ready static triangles, including 44,820,560 under the standard alpha mask. The prior expanded pass issued 210,161,940 and 136,694,800 respectively. This reduces submitted C3 triangles by 59.5%, and masked triangles by 67.2%.

| World | C2 hold p95 | C3 hold p50 | C3 hold p95 | C3 settled p95 |
| --- | ---: | ---: | ---: | ---: |
| Original | 6.517 ms | 12.709 ms | 13.554 ms | 13.528 ms |
| Expanded | 8.465 ms | 14.170 ms | 23.031 ms | 15.362 ms |

The full holds have 198 and 37 confirmed spans per cascade. The settled expanded tail has 28 confirmed spans and four workload samples. Original geometry and replaced instance counts stayed identical. C2 grew in this repeat and still needs a matched cost investigation. The change establishes that shadow admission was the expanded C3 bottleneck for the existing five tiers. It leaves the cost of distant geometry, masked fragments and cold coverage to be reduced separately. [Matched hold and settled reducer](../../../artifacts/shadow-architecture/caster-admission/comparison.json)

Ordinary Bevy directional visibility scans eligible casters for each camera/sun pair. Point and spot lights walk eligible meshes for each shared light map. The page BVH already accounts for off-screen caster influence during streaming. The ordinary shadow visibility lists still assemble separately. Existing forest replacement publications and cooked C2/C3 restore authenticate distinct ownership and must remain compatible with an ordinary caster hierarchy. [Visibility dispatch](../../../vendor/bevy_light/src/lib.rs) · [Page hierarchy](../../../crates/mundus-viewer/src/stream/placement_pages/coverage.rs)

Cooked C2/C3 D32 restore validates the packed caster input, sun direction, raster policy and cascade grid. Its allocation uses the current device's negotiated array-layer limit and the shared shadow account. The historical 256-layer cases remain capacity tests. The 216-layer validation used a specific resident cut and adapter grant. Dynamic geometry products need their own identity without projection or sun fields. [Atlas identity](../../../crates/mundus-world/src/shadow_atlas.rs) · [Restore admission](../../../crates/mundus-viewer/src/render/shadow_lod/tile_restore.rs)

## Reference findings

- Godot `25d0522345` extrudes receiver planes for directional caster rejection and uses its persistent scenario index for punctual light projections. Shared local maps relax single-view cuts when multiple cameras use them. Its depth mesh importer welds vertices for compatible raster inputs. [Directional culler](../../../examples/godot/servers/rendering/rendering_light_culler.cpp) · [Local visibility](../../../examples/godot/servers/rendering/renderer_scene_cull.cpp) · [Depth mesh](../../../examples/godot/scene/resources/3d/importer_mesh.cpp)
- Flax `533d9332` filters common draw records for each shadow frustum and supports static depth with dynamic composition. Linked contexts adopt the source transform under an explicit frame and origin contract. Its shadow contexts inherit the main model LOD policy. [Render list](../../../examples/flaxengine/Source/Engine/Renderer/RenderList.cpp) · [Shadow pass](../../../examples/flaxengine/Source/Engine/Renderer/Lighting/ShadowsPass.cpp)
- Skyrim Community Shaders `95e1f69d` prioritizes local updates by visibility, motion, nearby actors and cache age. Its heightfield shadow updates sweep strips using a sampled sun direction. A terrain-only product can inform distant coverage while detail casters keep their own geometry. [Local scheduler](../../../examples/skyrim-community-shaders/src/Features/LightLimitFix.cpp) · [Terrain update](../../../examples/skyrim-community-shaders/src/Features/TerrainShadows.cpp)
- Unreal VSM splits static and dynamic page invalidation and warns that coarse pages can still submit expensive non-Nanite casters. HDRP composes cached static depth with dynamic draws, paying for both backing and a blit. A moving light needs refreshed static depth, and view-dependent cascades need current view coverage. Meshoptimizer supports exact depth indexing across selected vertex streams, with UVs kept when alpha sampling requires them. [Epic VSM](https://dev.epicgames.com/documentation/en-us/unreal-engine/virtual-shadow-maps-in-unreal-engine) · [Unity HDRP](https://docs.unity3d.com/Packages/com.unity.render-pipelines.high-definition@17.0/manual/Shadows-in-HDRP.html#mixed-cached-shadow-maps) · [Meshoptimizer](https://github.com/zeux/meshoptimizer#shadow-indexing)

## Next integration

The viewer now publishes per-eye directional cuts from the existing placement BVH. The CPU suite passed 17 targeted tests. A cooked three-page fixture matched stock C0–C3 visibility in both eyes, visited two main-eye and one reflected-eye members, skipped rejected members and retained the off-screen caster. Editor move, undo and redo withdraw stale page membership. The initial coverage is verified fixed-AABB rigid batches. [Page producer](../../../crates/mundus-viewer/src/stream/placement_pages/shadow_visibility.rs)

The sun motion owner changes the actual light after its pending caster pages are ready. The current camera still advances using its active coverage. Thirteen focused CPU tests passed, including a case with pending off-screen casters. The automated flight records requested, applied and observed directions. [Flight motion witness](../../../crates/mundus-viewer/src/route/terrain_flight/sun.rs)

The ordinary game and editor now request compact opaque and masked rigid streams from actual direct shadow demand. The producer certifies the streamed source tier, reuses a packed product when available and otherwise prepares the same compiler product on a worker. GPU backing is shared across physical views and charged against the existing shadow memory account. It retains existing triangle order and alpha UV0, so exact streams alone do not remove triangles. Indirect, custom and deformed shadow draws retain their existing representation. [Runtime producer](../../../crates/mundus-viewer/src/render/shadow_lod/products.rs)

Run the integrated release on both Coastal packages, confirm actual compact submissions and repeat with the moving sun. Exercise the native point/spot motion fixture in game and editor. Extend hierarchical group rejection to point/spot and select coarser regional caster representations to reduce submitted triangles and masked work across the far cascades.
