# Reference index

The [materials library](../../materials/README.md) groups local publications, videos, transcripts and source snapshots by topic. The [supplied-file manifest](materials-manifest.json) records provenance, hashes and reading ranges for the original ten files. The optional `materials/` and `examples/` directories are ignored and may only be present in the primary checkout. Architecture and implementation contracts live with [project documentation](../architecture.md) and [source READMEs](../../crates/README.md).

## Local checkouts

These optional checkouts are under `examples/` in the primary checkout. The entries are a reading guide. Use the actual checkout revision and its license when citing or reusing code.

| Directory | Use | Origin | Root notices |
| --- | --- | --- | --- |
| `AnvilLOD` | Exterior LOD generation and asset-tool integration. | [Source](https://github.com/CageTV/AnvilLOD) | `LICENSE.txt` |
| `bevy_awesome_prod` | Locate Bevy projects with relevant production workloads. | [Source](https://github.com/ThierryBerger/bevy_awesome_prod) | `LICENSE` |
| `bevytiles` | Tile addressing and visibility at chunk boundaries. | [Source](https://github.com/ziv/bevytiles) | `LICENSE-APACHE`, `LICENSE-MIT` |
| `big_space` | Coordinate precision and hierarchical floating origins. | [Source](https://github.com/aevyrie/big_space) | `LICENSE-APACHE`, `LICENSE-MIT` |
| `binary_greedy_mesher_demo` | Greedy meshing and its attribute boundaries. | [Source](https://github.com/TanTanDev/binary_greedy_mesher_demo) | `LICENSE` |
| `BodySlide-and-Outfit-Studio` | TRI bodies, UV morphs and mesh metadata. | [Source](https://github.com/ousnius/BodySlide-and-Outfit-Studio) | `LICENSE` |
| `ByroRedux` | Bethesda archive readers and BSA/BA2 distinctions. | [Source](https://github.com/matiaszanolli/ByroRedux) | `LICENSE` |
| `flaxengine` | Mip and mesh LOD residency, render lists and skinned draw grouping. | [Source](https://github.com/flaxengine/flaxengine) | `LICENSE.md` |
| `godot` | Jolt temporary allocation scoped to a physics update. | [Source](https://github.com/godotengine/godot) | `COPYRIGHT.txt`, `LICENSE.txt` |
| `mudcrab` | Bethesda content import and runtime decisions. | [Source](https://github.com/Mudcrab-Team/mudcrab) | `LICENSE` |
| `Mutagen` | Plugin schema, FormKey identity and effective overrides. | [Source](https://github.com/Mutagen-Modding/Mutagen) | `LICENSE.txt` |
| `nifly` | NIF meshes, weights and source flags. | [Source](https://github.com/ousnius/nifly) | `LICENSE` |
| `nifskope` | NIF shader and skin partition interpretation. | [Source](https://github.com/fo76utils/nifskope) | `LICENSE.md` |
| `PGPatcher` | Material and shader flag migration. | [Source](https://github.com/hakasapl/PGPatcher) | `LICENSE` |
| `serde-hkx` | Havok data contracts and serde decoding. | [Source](https://github.com/SARDONYX-sard/serde-hkx) | `LICENSE-APACHE`, `LICENSE-MIT` |
| `serde-hkx-enhanced` | Havok reader variants and compatibility tests. | [Source](https://github.com/SARDONYX-sard/serde-hkx-enhanced) | `LICENSE` |
| `Skyrim VFX Editor Rust` | Local VFX authoring reference. | Local snapshot | — |
| `Skyrim-Animation-Studio` | Animation authoring workflow. | [Source](https://github.com/CultCCC/Skyrim-Animation-Studio) | `LICENSE` |
| `skyrim-community-shaders` | Material or lighting interpretation and scoped shader references. | [Source](https://github.com/community-shaders/skyrim-community-shaders) | `COPYING.txt` |
| `SR-Exterior-Cities-Patcher` | Separate exterior worldspaces and placement overrides. | [Source](https://github.com/TheOneAndOnlyJ3w3ls/SR-Exterior-Cities-Patcher) | `LICENSE.md`, `LICENSE.txt` |
| `stride` | Start with [StreamingManager](../../examples/stride/sources/engine/Stride.Rendering/Streaming/StreamingManager.cs) for memory budgets and target residency, then follow [StreamingTexture](../../examples/stride/sources/engine/Stride.Rendering/Streaming/StreamingTexture.cs) for asynchronous mip loading and texture swaps. [ContentStorage](../../examples/stride/sources/core/Stride.Core.Serialization/Streaming/ContentStorage.cs) maps stored chunks to byte ranges. | [Source](https://github.com/stride3d/stride) | `LICENSE.md` (MIT), `THIRD-PARTY-NOTICES.md` |
| `TES5Edit` | Independent record and override validation. | [Source](https://github.com/TES5Edit/TES5Edit) | `LICENSE.txt` |
| `TreeLODGen` | Far vegetation generation. | [Source](https://github.com/Cl3mus33/TreeLODGen) | `LICENSE` |
| `veloren` | Chunk streaming and voxel rendering in a large Rust game. | [Source](https://gitlab.com/veloren/veloren) | `LICENSE` |

## Focused notes

- [Source-reading notes](RESEARCH.md) point to concrete terrain, streaming, and import behavior in external source.
- [Skill sources](SKILL-SOURCES.md) records skill provenance and licenses.
