# Reference index

The [materials library](../../materials/README.md) groups local publications, videos, transcripts and source snapshots by topic. The [supplied-file manifest](materials-manifest.json) records provenance, hashes and reading ranges for the original ten files. Downloaded materials and reference checkouts under `examples/` may only be present in the primary checkout. The repository includes the five project-authored world streaming notes listed below. Architecture and implementation contracts live with [project documentation](../architecture.md) and [source READMEs](../../crates/README.md).

For Windows packed I/O, the local comparison follows MPQ readers in the Benilla family, Mudcrab archive conversion, and storage paths in Godot, Flax and Stride. It covers independent file handles, read windows and the limits of applying those designs to private shard validation and runtime requests. [Packed I/O source comparison](../../materials/geometry-and-terrain/client-forks/windows-packed-io.md)

For renderer resource delivery, the [GPU upload source comparison](../../materials/geometry-and-terrain/client-forks/renderer-resource-delivery.md) follows batching, mapped staging ownership, queue submission and retirement in the local client forks and rendering engines.

The [Editor picking comparison](../../materials/geometry-and-terrain/client-forks/editor-packed-picking.md) traces the source identities returned by CPU queries in the WoW clients, Mudcrab, Flax and Godot, and the on-demand GPU readback in Stride.

For distant world streaming, Roblox SLIM illustrates how lightweight visual stand-ins preserve coverage when full model instances stream out. The [local streaming collection](../../materials/world-streaming-hlod/README.md#roblox-slim) includes both the engineering article and the creator guide. [Roblox engineering](https://about.roblox.com/newsroom/2025/12/introducing-roblox-slim-scalable-lightweight-interactive-models) · [Creator documentation](https://github.com/Roblox/creator-docs/blob/main/content/en-us/workspace/streaming/slim.md)

For resident static geometry, Sucker Punch describes shared instance records across LODs and materials, compute and indirect submission, and previous-depth occlusion. Haar and Aaltonen describe per-view filtering, counted batches and a current-depth recovery pass for temporal occlusion. [Zen of Streaming, rendering section](https://archive.thedatadungeon.com/ghost_of_tsushima_2020/documents/gdc_2021/ghost_streaming_gdc2021.pdf) · [Samurai Landscapes](https://gdcvault.com/play/1027352/Samurai-Landscapes-Building-and-Rendering) · [GPU-Driven Rendering Pipelines](../../materials/geometry-and-terrain/README.md)

## Local checkouts

These optional checkouts are under `examples/` in the primary checkout. The entries are a reading guide, not an exhaustive list of relevant subsystems. Use the actual checkout revision and its license when citing or reusing code.

| Directory | Use | Origin | Root notices |
| --- | --- | --- | --- |
| `AetherRust` | Skyrim SE/LE particle and VFX authoring with typed node graphs and undo/redo. | [Source](https://github.com/Newrite/AetherRust) | `Cargo.toml` (GPL-3.0) |
| `AnvilLOD` | Exterior LOD generation and asset-tool integration. | [Source](https://github.com/CageTV/AnvilLOD) | `LICENSE.txt` |
| `benilla` | WoW client renderer, native Vulkan surface recovery, static world and palette ownership, and the move to Bevy 0.20. | [Source](https://github.com/samwhosung/benilla) | `LICENSE-MIT`, `LICENSE-APACHE` |
| `benilla-wotlk` | Bevy Render and ECS patch set, Metal staging reuse, pipeline warmup and Windows archive I/O. | [Source](https://github.com/Onixaz/benilla-wotlk) | `LICENSE-MIT`, `LICENSE-APACHE` |
| `bevy_awesome_prod` | Locate Bevy projects with relevant production workloads. | [Source](https://github.com/ThierryBerger/bevy_awesome_prod) | `LICENSE` |
| `bevy-upstream` | Compare the vendored renderer with the Bevy source revision in `vendor/README.md`. `examples/large_scenes/bevy_city` and `examples/stress_tests/many_cubes.rs` exercise stock scene submission. | [Source](https://github.com/bevyengine/bevy) | `LICENSE-APACHE`, `LICENSE-MIT` |
| `bevytiles` | Tile addressing and visibility at chunk boundaries. | [Source](https://github.com/ziv/bevytiles) | `LICENSE-APACHE`, `LICENSE-MIT` |
| `big_space` | Coordinate precision and hierarchical floating origins. | [Source](https://github.com/aevyrie/big_space) | `LICENSE-APACHE`, `LICENSE-MIT` |
| `binary_greedy_mesher_demo` | Greedy meshing and its attribute boundaries. | [Source](https://github.com/TanTanDev/binary_greedy_mesher_demo) | `LICENSE` |
| `BodySlide-and-Outfit-Studio` | TRI bodies, UV morphs and mesh metadata. | [Source](https://github.com/ousnius/BodySlide-and-Outfit-Studio) | `LICENSE` |
| `ByroRedux` | Bethesda archive readers and BSA/BA2 distinctions, content integration, and groundcover techniques. See the [groundcover design notes](../../examples/ByroRedux/docs/engine/exal-groundcover.md) for procedural vegetation and grass rendering references. | [Source](https://github.com/matiaszanolli/ByroRedux) | `LICENSE` |
| `flaxengine` | Asset and mip streaming, mesh LOD residency, terrain LOD, render lists and skinned draw grouping, shadow atlases and cascade update scheduling, reflections, Global SDF and DDGI. | [Source](https://github.com/flaxengine/flaxengine) | `LICENSE.md` |
| `godot` | Asset import and automatic mesh LOD generation, compact shadow meshes, BVH and visibility ranges, caster culling, rendering backends and shader pipelines, reflection probes, editor architecture, and Jolt temporary allocation scoped to a physics update. | [Source](https://github.com/godotengine/godot) | `COPYRIGHT.txt`, `LICENSE.txt` |
| `manila` | WoW client planar reflection, room-light ownership and browser render preparation. | [Source](https://github.com/Yuukiring/manila) | `LICENSE-MIT`, `LICENSE-APACHE` |
| `mudcrab` | Bethesda content import, Bevy correctness patches, and retail lighting and compositing. | [Source](https://github.com/Mudcrab-Team/mudcrab) | `LICENSE` |
| `Mutagen` | Plugin schema, FormKey identity and effective overrides. | [Source](https://github.com/Mutagen-Modding/Mutagen) | `LICENSE.txt` |
| `nifly` | NIF meshes, weights and source flags. | [Source](https://github.com/ousnius/nifly) | `LICENSE` |
| `nifskope` | NIF shader and skin partition interpretation. | [Source](https://github.com/fo76utils/nifskope) | `LICENSE.md` |
| `PGPatcher` | Material and shader flag migration. | [Source](https://github.com/hakasapl/PGPatcher) | `LICENSE` |
| `serde-hkx` | Havok data contracts and serde decoding. | [Source](https://github.com/SARDONYX-sard/serde-hkx) | `LICENSE-APACHE`, `LICENSE-MIT` |
| `serde-hkx-enhanced` | Havok reader variants and compatibility tests. | [Source](https://github.com/SARDONYX-sard/serde-hkx-enhanced) | `LICENSE` |
| `Skyrim-Animation-Studio` | Animation authoring workflow. | [Source](https://github.com/CultCCC/Skyrim-Animation-Studio) | `LICENSE` |
| `skyrim-community-shaders` | Bethesda material and lighting interpretation, terrain shadows, local-light shadow scheduling, reflections, grass lighting, and atmospheric and volumetric rendering techniques. | [Source](https://github.com/community-shaders/skyrim-community-shaders) | `COPYING.txt` |
| `SR-Exterior-Cities-Patcher` | Separate exterior worldspaces and placement overrides. | [Source](https://github.com/TheOneAndOnlyJ3w3ls/SR-Exterior-Cities-Patcher) | `LICENSE.md`, `LICENSE.txt` |
| `stride` | Asset compilation, content databases and chunk storage, texture residency and asynchronous mip streaming, graphics resource reuse, parallel render preparation and command recording, modular rendering and VXGI. | [Source](https://github.com/stride3d/stride) | `LICENSE.md` (MIT), `THIRD-PARTY-NOTICES.md` |
| `TES5Edit` | Independent record and override validation. | [Source](https://github.com/TES5Edit/TES5Edit) | `LICENSE.txt` |
| `TreeLODGen` | Far vegetation generation. | [Source](https://github.com/Cl3mus33/TreeLODGen) | `LICENSE` |
| `veloren` | Chunk streaming and voxel rendering in a large Rust game. | [Source](https://gitlab.com/veloren/veloren) | `LICENSE` |
| `wenilla` | WoW client browser loading and readiness, plus a native Vulkan HAL patch. | [Source](https://github.com/Arnesen/wenilla) | `LICENSE-MIT`, `LICENSE-APACHE` |

## Engine source entry points

Use these starting points to locate the relevant implementation, then follow its dependencies and callers. Compare architectural contracts and measured costs rather than adopting reference defaults as project requirements.

- **FlaxEngine:** [Content](../../examples/flaxengine/Source/Engine/Content/) and [StreamingTexture.cpp](../../examples/flaxengine/Source/Engine/Graphics/Textures/StreamingTexture.cpp) for resource lifecycles; [RenderList.cpp](../../examples/flaxengine/Source/Engine/Renderer/RenderList.cpp) and the [renderer](../../examples/flaxengine/Source/Engine/Renderer/) for preparation and submission; [ShadowsPass.cpp](../../examples/flaxengine/Source/Engine/Renderer/Lighting/ShadowsPass.cpp) for shadow scheduling and caching; [GlobalSignDistanceFieldPass.cpp](../../examples/flaxengine/Source/Engine/Renderer/Utils/GlobalSignDistanceFieldPass.cpp) for spatial SDF updates.
- **Godot:** [ImporterMesh](../../examples/godot/scene/resources/3d/importer_mesh.cpp) for LOD and shadow mesh generation; [renderer_scene_cull.cpp](../../examples/godot/servers/rendering/renderer_scene_cull.cpp) for spatial queries, visibility and light-caster selection; [RenderingDevice renderer](../../examples/godot/servers/rendering/renderer_rd/) for render preparation, shadow passes, materials and shader pipelines; [editor](../../examples/godot/editor/) for asset import and authoring workflows.
- **Stride:** [StreamingManager](../../examples/stride/sources/engine/Stride.Rendering/Streaming/StreamingManager.cs) and [StreamingTexture](../../examples/stride/sources/engine/Stride.Rendering/Streaming/StreamingTexture.cs) for memory budgets, target residency, asynchronous mip loading and texture swaps; [ContentStorage](../../examples/stride/sources/core/Stride.Core.Serialization/Streaming/ContentStorage.cs) for chunk byte ranges; [Asset Compiler](../../examples/stride/sources/assets/Stride.Core.Assets/Compiler/) and [ObjectDatabase](../../examples/stride/sources/core/Stride.Core.Serialization/Storage/ObjectDatabase.cs) for compiled assets and storage; [RenderSystem](../../examples/stride/sources/engine/Stride.Rendering/Rendering/RenderSystem.cs) for parallel extraction, preparation and backend-dependent command recording; [GraphicsResourceAllocator](../../examples/stride/sources/engine/Stride.Graphics/GraphicsResourceAllocator.cs) for temporary resource reuse; [Stride.Voxels](../../examples/stride/sources/plugins/Voxels/Stride.Voxels/) for voxelization and cone tracing.
- **Skyrim Community Shaders:** [TerrainShadows.cpp](../../examples/skyrim-community-shaders/src/Features/TerrainShadows.cpp) for large-scale terrain shadow updates; [LightLimitFix.cpp](../../examples/skyrim-community-shaders/src/Features/LightLimitFix.cpp) for local-light shadow scheduling; [feature implementations](../../examples/skyrim-community-shaders/src/Features/) for lighting and material integration with Bethesda content.

## Focused notes

- The [records synthesis](../../materials/geometry-and-terrain/client-forks/records-research/synthesis.md) reconciles four studies of identity, storage, schemas and mod resolution against the accepted placement lookup. The [first slice specification](../../materials/geometry-and-terrain/client-forks/records-research/first-slice.md) follows a shared material and a game-owned weapon definition through the cooker, Game and Editor.
- The [world streaming synthesis](../../materials/geometry-and-terrain/client-forks/world-streaming-research/synthesis.md) draws on studies of the [WoW client family](../../materials/geometry-and-terrain/client-forks/world-streaming-research/wow-family/README.md), [persistent world state](../../materials/geometry-and-terrain/client-forks/world-streaming-research/world-state/README.md), [resource pipelines](../../materials/geometry-and-terrain/client-forks/world-streaming-research/resource-pipeline/README.md) and [Mundus at the research revision](../../materials/geometry-and-terrain/client-forks/world-streaming-research/mundus/README.md). See the [current lookup scope](../STATE.md) and [reproduction commands](../../crates/mundus-world/examples/README.md#stable-placement-id-lookup). The [Coastal acceptance report and raw measurements](../../artifacts/placement-id-lookup-b025abf5/README.md) are local to the primary checkout.
- [Source-reading notes](RESEARCH.md) point to concrete terrain, streaming, and import behavior in external source.
- [Client engine forks and renderer patches](../../materials/geometry-and-terrain/client-forks/README.md) traces the local WoW clients and Mudcrab to their published dependency bases, active paths and Mundus comparisons.
- [Skill sources](SKILL-SOURCES.md) records skill provenance and licenses.
