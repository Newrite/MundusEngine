# Reference index

The ignored `materials/` and `examples/` directories belong to the primary checkout. Linked worktrees use the same read-only source copies. Consult the references that fit the subsystem under investigation. The [research notes](RESEARCH.md) describe decisions and limits. The [materials manifest](materials-manifest.json) records authors, SHA-256, and page or line ranges for all ten supplied files. Source scope is defined by [project requirements](../requirements.md).

## Supplied files

| File in `materials/` | When to read |
| --- | --- |
| [Streaming the world of Horizon Zero Dawn.pdf](../../materials/world-streaming-hlod/supplied/Streaming%20the%20world%20of%20Horizon%20Zero%20Dawn.pdf) | Asset graphs, shared residency, independent pack products and asynchronous job stages. |
| [Ruskin_Elan_SunsetOverdriveStreaming.pdf](../../materials/world-streaming-hlod/supplied/Ruskin_Elan_SunsetOverdriveStreaming.pdf) | Zones, stand-ins, activation and teardown spikes, teleport and soak workloads. |
| [ghost_streaming_gdc2021.pdf](../../materials/world-streaming-hlod/supplied/ghost_streaming_gdc2021.pdf) | Offline terrain conversion, seams, packing and independent mesh LOD and mip reads. |
| [Scaling+Tools+for_Marcelis_David.pdf](../../materials/world-streaming-hlod/supplied/Scaling%2BTools%2Bfor_Marcelis_David.pdf) | Dependency-aware cook caches and shared editor/runtime asset metadata. |
| [gpugcm.pdf](../../materials/geometry-and-terrain/terrain/gpugcm.pdf) | Nested elevation sampling and boundaries between terrain LODs. |
| [GPU-driven-instancing.txt](../../materials/geometry-and-terrain/gpu-driven/GPU-driven-instancing.txt) | Preserving selection identity through retained and compacted draws. |
| [The Visibility Buffer A Cache-Friendly.pdf](../../materials/geometry-and-terrain/gpu-driven/The%20Visibility%20Buffer%20A%20Cache-Friendly.pdf) | Triangle/instance visibility keys, deferred material lookup and bandwidth trade-offs. |
| [GDCEU2016-Engel.pdf](../../materials/geometry-and-terrain/gpu-driven/GDCEU2016-Engel.pdf) | Cluster filtering and shared geometry input for independently culled views. |
| [The Road to 60 fps in The Witcher 4 Unreal Engine 5.txt](../../materials/unreal-fest-and-rendering/talks/witcher4-road-to-60fps-root-transcript.txt) | CPU/Render/GPU critical paths, command finalization, foliage, and bounded RT. |
| [bevy_streaming.txt](../../materials/world-streaming-hlod/supplied/bevy_streaming.txt) | Terrain and coordinate examples. Use the pinned source comparison in the research notes before using API or lifecycle claims. |

## Topical collections

The [local materials index](../../materials/README.md) links offline publications, slides, videos, transcripts, code, licenses and publisher URLs. The collection is local to the primary checkout.

| Collection | Entry points |
| --- | --- |
| [World streaming and HLOD](../../materials/world-streaming-hlod/README.md) | World Partition, impostors, derived data, Stride's build pipeline, Flax streaming and cluster LOD generation. |
| [Geometry and terrain](../../materials/geometry-and-terrain/README.md) | GPU-driven pipelines, visibility buffers, clipmaps, vegetation representation and streaming terrain shadows. |
| [Lighting](../../materials/lighting/README.md) | DDGI, denoising, FidelityFX, ray tracing, shadow maps, ambient occlusion and volumetric lighting. |
| [Unreal Fest and rendering](../../materials/unreal-fest-and-rendering/README.md) | The Witcher 4 streaming and frame-time talks, hitch diagnosis, virtual shadow maps and planar reflections. |
| [Frame profiling](../../materials/profiling/README.md) | PresentMon's command-line capture and interpretation of presentation metrics. |

## Local checkouts

Each directory is under `examples/`. HEAD, configured public origin, and root license or attribution files were inspected locally on 2026-11-25. Changes in a checkout after that date require reading its actual revision and terms.

| Directory | Use | Origin and HEAD | Root notices |
| --- | --- | --- | --- |
| `AnvilLOD` | Exterior LOD generation and asset-tool integration. | [Source](https://github.com/CageTV/AnvilLOD) · `e10cb46219727d819a298b2c4a0c23e6f6228d20` | `LICENSE.txt` |
| `bevy_awesome_prod` | Locate Bevy projects with relevant production workloads. | [Source](https://github.com/ThierryBerger/bevy_awesome_prod) · `4012a300db85b538c9fbc2ba774ad63b88705002` | `LICENSE` |
| `bevytiles` | Tile addressing and visibility at chunk boundaries. | [Source](https://github.com/ziv/bevytiles) · `483ed4daea55089720abec31f178c9394a6837f7` | `LICENSE-APACHE`, `LICENSE-MIT` |
| `big_space` | Coordinate precision and hierarchical floating origins. | [Source](https://github.com/aevyrie/big_space) · `1cdf1ad0a32ec1295181e7b5d25b38695ea84135` | `LICENSE-APACHE`, `LICENSE-MIT` |
| `binary_greedy_mesher_demo` | Greedy meshing and its attribute boundaries. | [Source](https://github.com/TanTanDev/binary_greedy_mesher_demo) · `c2055321b99f5f17096bab606e3fef755ac3a392` | `LICENSE` |
| `BodySlide-and-Outfit-Studio` | TRI bodies, UV morphs and mesh metadata. | [Source](https://github.com/ousnius/BodySlide-and-Outfit-Studio) · `b32b6b31d21d16f62bdd7517d15847c046389a1a` | `LICENSE` |
| `ByroRedux` | Bethesda archive readers and BSA/BA2 distinctions. | [Source](https://github.com/matiaszanolli/ByroRedux) · `f1b3c39b69bda43e8d49c1aef8f40a57ba7508f2` | `LICENSE` |
| `flaxengine` | Mip and mesh LOD residency, render lists and skinned draw grouping. | [Source](https://github.com/flaxengine/flaxengine) · `533d9332f34a98f1e858203cfca390ac94538c45` | `LICENSE.md` |
| `godot` | Jolt temporary allocation scoped to a physics update. | [Source](https://github.com/godotengine/godot) · `25d0522345fb8b58cc469b6760dd73c04b0f0186` | `COPYRIGHT.txt`, `LICENSE.txt` |
| `mudcrab` | Bethesda content import and runtime decisions. | [Source](https://github.com/Mudcrab-Team/mudcrab) · `56ddb5f4d2489ac7634945dcb0dfe9aa791ccccd` | `LICENSE` |
| `Mutagen` | Plugin schema, FormKey identity and effective overrides. | [Source](https://github.com/Mutagen-Modding/Mutagen) · `b55de3715229bca562f99baa3dcae5c001f812d7` | `LICENSE.txt` |
| `nifly` | NIF meshes, weights and source flags. | [Source](https://github.com/ousnius/nifly) · `c75e67627c6629e2362c787d39670092bc2fda95` | `LICENSE` |
| `nifskope` | NIF shader and skin partition interpretation. | [Source](https://github.com/fo76utils/nifskope) · `380631a408c54f82bfbd70786c75e8bfa4945ecb` | `LICENSE.md` |
| `PGPatcher` | Material and shader flag migration. | [Source](https://github.com/hakasapl/PGPatcher) · `f690f2fcb5a1588363ebdeb18fcea5d487507f68` | `LICENSE` |
| `serde-hkx` | Havok data contracts and serde decoding. | [Source](https://github.com/SARDONYX-sard/serde-hkx) · `3f53c0596dd916c964d7efe71fb514cc74430a51` | `LICENSE-APACHE`, `LICENSE-MIT` |
| `serde-hkx-enhanced` | Havok reader variants and compatibility tests. | [Source](https://github.com/SARDONYX-sard/serde-hkx-enhanced) · `8246ce8c693781fb99eab0db94cc630bc107b17d` | `LICENSE` |
| `Skyrim VFX Editor Rust` | Local VFX authoring reference. | Local snapshot · `4030290ccf83e4bab2af0e9798bf45d67cf67cd8` | — |
| `Skyrim-Animation-Studio` | Animation authoring workflow. | [Source](https://github.com/CultCCC/Skyrim-Animation-Studio) · `0a6973342b37006dc06bd626a148c38133ced18b` | `LICENSE` |
| `skyrim-community-shaders` | Material or lighting interpretation and scoped shader references. | [Source](https://github.com/community-shaders/skyrim-community-shaders) · `95e1f69d33a1ccc8ea1464039b456e0593183f21` | `COPYING.txt` |
| `SR-Exterior-Cities-Patcher` | Separate exterior worldspaces and placement overrides. | [Source](https://github.com/TheOneAndOnlyJ3w3ls/SR-Exterior-Cities-Patcher) · `dc919d97e17dd741a994c25e8e58bcdd71448612` | `LICENSE.md`, `LICENSE.txt` |
| `stride` | Start with [StreamingManager](../../examples/stride/sources/engine/Stride.Rendering/Streaming/StreamingManager.cs) for memory budgets and target residency, then follow [StreamingTexture](../../examples/stride/sources/engine/Stride.Rendering/Streaming/StreamingTexture.cs) for asynchronous mip loading and texture swaps. [ContentStorage](../../examples/stride/sources/core/Stride.Core.Serialization/Streaming/ContentStorage.cs) maps stored chunks to byte ranges. | [Source](https://github.com/stride3d/stride/tree/d2f359a3fea6aba6ea91692da25868bd1c09b3f1) · `d2f359a3fea6aba6ea91692da25868bd1c09b3f1` | `LICENSE.md` (MIT), `THIRD-PARTY-NOTICES.md` |
| `TES5Edit` | Independent record and override validation. | [Source](https://github.com/TES5Edit/TES5Edit) · `d1960eaf5699da3bdd56447a561daac9511efbb1` | `LICENSE.txt` |
| `TreeLODGen` | Far vegetation generation. | [Source](https://github.com/Cl3mus33/TreeLODGen) · `4b29e3fac572126c9a9e4b2d1316422fdb59029d` | `LICENSE` |
| `veloren` | Chunk streaming and voxel rendering in a large Rust game. | [Source](https://gitlab.com/veloren/veloren) · `6c99b292e0c3cbb5ab9c76e2c2f83a3ce73b295c` | `LICENSE` |

## Focused notes

- [Grass rebuild allocation](grass-rebuild-allocation.md) records the direct writer decision and the scope of the allocator measurements.
- [Rigid shadow geometry](rigid-shadow-geometry.md) describes compact depth products, cache identity and source fallbacks.
- [Skill sources](SKILL-SOURCES.md) records provenance and license references for project skills.
