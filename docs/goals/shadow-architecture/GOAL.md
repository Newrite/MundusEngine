# Goal 03 — Scalable Dynamic Shadow Architecture

## Objective

Establish a scalable and efficient shadow rendering architecture for large open worlds, supporting moving directional lights, local lights, dynamic casters, and multiple rendering views.

Reduce the fundamental cost of shadow rendering before relying on caching to eliminate repeated work.

Build upon `83225ee7` in `goal/engine-foundation` and follow `AGENTS.md`.

## Requirements

- Establish independent shadow geometry selection for directional, point, and spot lights. Shadows must not force unnecessary detail in other rendering passes.
- Reuse existing Asset LODs and spatial HLODs. Generate optimized depth-only meshes, shadow LODs, and specialized caster proxies where beneficial.
- Select caster representations according to shadow resolution, receiver importance, spatial scale, and perceptual quality.
- Use hierarchical spatial culling to reject irrelevant caster groups before individual processing. Reuse existing BVH, placement pages, and HLOD hierarchies where appropriate. Preserve relevant off-screen casters.
- Separate detailed local shadows from large-scale terrain and distant environmental shadowing.
- Share compatible shadow data, caster geometry, prepared resources, and GPU backing across rendering consumers.
- Separate static and dynamic caster work. Reuse valid shadow maps without unnecessarily rerasterizing unchanged geometry.
- Keep caster geometry and spatial acceleration structures reusable independently of shadow map validity. Light movement must not require unnecessary reconstruction or re-upload of scene geometry.
- Support continuous sun movement, moving local lights, animated vegetation, dynamic objects, mod overrides, and editor changes.
- Schedule shadow updates according to visual importance, light movement, caster changes, and available frame time.
- Integrate shadow resources with shared memory management and pressure-driven residency. Remove unjustified isolated capacity restrictions.
- Maintain efficient cached and uncached paths. Cache misses and invalidations must not restore excessive full-detail workloads.

Evaluate shadow quality by its visible effect on receivers rather than pixel-perfect equivalence of intermediate depth maps.

## Derived Shadow Geometry

Extend the existing shared asset compiler and persistent derived asset cache to automatically generate missing shadow meshes, shadow LODs, and spatial caster representations.

- Support offline cooking, startup generation, and asynchronous on-demand preparation through the same compilation pipeline.
- Reuse suitable authored representations and support explicit overrides.
- Generate asset-level representations per unique asset, not per placement or light. Generate spatial representations per affected world region.
- Resolve effective assets through the VFS and incrementally regenerate affected products when source assets, relevant material dependencies, placements, or compilation settings change.
- Share compilation mechanisms and cached products between the game, editor, and standalone cooker.
- Keep derived caster geometry independent of camera movement, light movement, shadow map invalidation, and GPU residency.

Do not require manual shadow mesh authoring or full-world recompilation. Avoid blocking world startup on nonessential derived asset generation.

## Implementation

Audit the existing Bevy shadow pipeline, caster traversal, cascade configuration, shadow LOD policies, live and restored atlases, and local-light shadow scheduling.

Investigate the current 5.8 km directional shadow range, conservative 0.5-texel LOD threshold, specialized C2/C3 substitution paths, historical 256-layer atlas restriction, and exact fixed-sun cache contracts.

Study the actual implementations in the local reference repositories:

- `F:/MundusEngine/examples/godot`
- `F:/MundusEngine/examples/flaxengine`
- `F:/MundusEngine/examples/skyrim-community-shaders`

Also consider relevant techniques from Unreal Engine, Unity HDRP, meshoptimizer, and existing project reference materials.

Consolidate existing mechanisms into a coherent production architecture. Prefer eliminating unnecessary caster processing and reducing geometry complexity over adding narrow caching experiments around expensive defaults.

Complete the Asset LOD, HLOD, and asset compiler integration necessary for scalable shadow rendering.

## Acceptance

- Demonstrate substantial shadow performance improvements with caching disabled, cold, invalidated, and fully warmed.
- Verify efficient rendering during continuous sun movement, camera traversal, rapid turns, and changing scene content.
- Verify stationary and moving point and spot lights with static geometry and dynamic casters.
- Demonstrate effective shadow LOD/HLOD selection, hierarchical caster rejection, and reduced geometry and alpha-mask workloads.
- Verify automatic derived geometry generation, warm cache reuse, authored overrides, and incremental regeneration after mod and editor changes.
- Verify that shadow map invalidation does not unnecessarily invalidate reusable caster geometry and prepared resources.
- Avoid redundant shadow rasterization across compatible views.
- Preserve acceptable visual quality, stable transitions, relevant off-screen shadows, and coherent dynamic updates.
- Measure CPU caster processing, submitted geometry, GPU shadow time, update costs, cache reuse, invalidation behavior, and frame-time spikes.
- Validate ordinary release game and editor execution on both original and expanded Coastal workloads.

Document the resulting architecture, measured performance, visual trade-offs, and remaining limitations.

Complete and integrate the production implementation.