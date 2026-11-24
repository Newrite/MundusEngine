# Goal 02 — Unified Resource Residency & Streaming

## Objective

Establish a unified, scalable resource residency and streaming architecture that eliminates unnecessary loading, unloading, reconstruction, allocation churn, and frame-dependent serialization.

Build upon Adaptive Global Memory Management and the startup improvements integrated at `5fce4266` in `goal/engine-foundation`.

Follow `AGENTS.md`.

## Requirements

- Separate resource demand, residency, and validity. Loss of demand must not automatically trigger eviction.
- Retain valid, reusable resources while the shared memory budget permits. Reclaim memory according to actual pressure, priority, reuse likelihood, and recreation cost.
- Extend active participation in shared memory management to meshes, textures, terrain, vegetation, HLOD, shadow caches, and reflection resources. Passive accounting through driver-reported usage is not equivalent to coordinated residency and reclamation.
- Share resource residency across rendering consumers without introducing independent retention systems for individual passes.
- Allow multiple useful mesh LODs and texture representations to remain resident simultaneously. Residency must not dictate rendering detail.
- Reuse existing allocations, handles, and prepared resources whenever possible.
- Preserve valid coverage during loading, replacement, invalidation, and GPU-safe retirement.
- Support bounded concurrent reading, decoding, preparation, uploads, and publication. Independent requests must not be unnecessarily serialized by individual render frames, GPU acknowledgements, or unrelated pending retirements.
- Replace unjustified isolated residency caps with shared budget participation. Preserve technically justified allocation granularity, throughput limits, and specialized ownership.
- Remove obsolete configuration fields, including superseded mesh and texture capacity settings, once their responsibilities have been replaced.

Keep residency management incremental and inexpensive on frame-critical threads.

## Implementation

Audit existing resource lifecycle policies and consolidate duplicated mechanisms around the shared memory management architecture.

Preserve the recently integrated startup improvements, grouped editor rendering, correct terrain presentation order, and independent admission while unrelated resources await retirement.

Investigate the remaining single-job streaming bottlenecks and improve pipeline throughput through bounded concurrency and appropriate backpressure.

Revisit the historical `mesh_retained_detail_bytes` experiment. Retention eliminated repeated reads and reduced instance rebinding by approximately 25%, but GPU Graph p95 increased from 76.91 to 78.16 ms and from 76.59 to 78.66 ms in two paired comparisons.

Identify whether the regression came from geometry selection, batching, shadow or reflection workloads, synchronization, or other side effects. Do not treat retention itself as the established cause.

## Representative Streaming Workload

Extend Coastal Highlands with several thousand distinct mesh and texture assets distributed throughout the world.

The assets do not need individually unique artistic designs. The purpose is to create representative resource diversity, memory consumption, and changing streaming demand.

Include:

- Thousands of independently addressable mesh and texture resources.
- Different mesh sizes, vertex counts, and authored LOD chains.
- Different texture resolutions, formats, and mip chains.
- Representative materials using base color, normal, roughness, metallic, and other applicable texture channels.
- A mixture of shared and unique resources.
- Spatial distribution that exercises resource loading, retention, eviction, and reloading during traversal.

Ensure resource diversity produces genuinely distinct cooked payloads where intended. Renaming identical assets that are subsequently deduplicated does not establish a representative streaming workload.

Generate the extended dataset reproducibly through the ordinary asset pipeline. Its working set must be large enough to exercise memory pressure under controlled budgets without requiring the entire world to remain resident.

## Acceptance

- Previously loaded resources remain reusable after camera turns, LOD transitions, temporary loss of visibility, and repeated traversal when memory permits.
- Warm traversal eliminates avoidable reads, uploads, allocations, and instance rebinding.
- All major resource-owning subsystems participate in coordinated memory budgeting and reclamation.
- Retention does not unintentionally increase rendered geometry or shading workload.
- Streaming preparation progresses concurrently within memory and throughput budgets without unnecessary global stalls.
- Memory pressure triggers prioritized, GPU-safe reclamation, and recovery restores appropriate working sets.
- Memory consumption stabilizes across repeated workloads.
- Preserve the established startup performance on the original Coastal dataset. Measure cold and warm startup separately.
- Validate the expanded asset workload during continuous traversal, camera turns, repeated visits, and runtime memory budget changes.
- Measure streaming throughput, queue latency, cache reuse, eviction reasons, repeated reads, GPU uploads, allocation churn, RAM/VRAM usage, and frame-critical CPU overhead.

Verify ordinary release game and editor execution under native memory budgets and controlled pressure.

Document the architecture, measured behavior, and remaining limitations. Complete and integrate the production implementation rather than stopping at isolated experiments.