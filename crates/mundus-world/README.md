# World records and authoring

Mount `data/portal-lab` as the loose authoring root. Portal Lab is an original two-space map with a cool stone courtyard, a warm observatory, and a single bidirectional opening at `courtyard-observatory`. From the spawn, move along −Z through the courtyard opening. The observatory opens toward +X. Its near column partly occludes the orrery as the view moves laterally.

## World and user-layer resources

| Logical key | Record fields |
| --- | --- |
| `world/portal-lab/index.json` | `version`, `representation`, world `id`, `spawn`, `spaces`, `portals`, `textures`, `base_objects`, `meshes` |
| `world/portal-lab/spaces/courtyard.json` | `version`, `space`, `placements`, `terrain` or `terrain_pages`, `sun`, `water_surfaces`, `grass_patches` |
| `world/portal-lab/spaces/observatory.json` | `version`, `space`, `placements`, `terrain` or `terrain_pages`, `sun`, `water_surfaces`, `grass_patches` |
| `world/portal-lab/edits.json` | `version`, `world`, `portals`, `placements`, `terrain_samples`, `suns` |
| `*.rgba8`, `*.rg8` | Tight material texture mip chain |
| `*.mesh` | Contiguous indexed mesh LOD ranges |
| `terrain/{space}/{x}-{z}-{coarse|fine}.terrain` | Derived terrain page payload |
| `terrain/{space}/overview/{level}/{x}-{z}.terrain` | Derived medium- and far-terrain tile payload |
| `placement-pages/{scope}/index.json` | Opt-in cooked space metadata and placement page descriptors |
| `placement-pages/{scope}/environment.json` | Optional cooked water and grass metadata |
| `placement-pages/{scope}/{x}_{z}_{shard}.json` | One independently readable placement page |

The world index and scene records declare `version: 8`. The sparse user layer declares `version: 8`. Readers validate the version for each record type and reject older versions and unknown fields. Resource names are canonical relative paths with lowercase ASCII components. A space has its own `id`, `scene` payload path, and axis-aligned `bounds` with finite, strictly increasing XYZ `min` and `max`. Space IDs and resource paths are each unique within the world. Resource paths cannot conflict as files and directories. Use record IDs matching `[a-z0-9][a-z0-9_-]*`.

A pose has finite XYZ `translation` and XYZW `rotation` in the space's local coordinates. Quaternion length squared must be within 0.0001 of one. A placement has an `id` unique inside its space, a `pose`, and a `base` referencing a world-unique base object ID. It may carry the typed `marker` value `inspectable`. Placements and base objects can carry independent `origin` strings for provenance. The cooker preserves those strings as authored.

A base object carries RGB `color` with components in `[0, 1]` and `geometry`. Geometry uses a `kind` tag. A `primitive` carries a `primitive` object with a `shape` tag and positive finite dimensions. A `box` has full XYZ `size`, a `sphere` has `radius`, and a `cylinder` has `radius` and full Y-axis `height`. A `mesh` carries the `mesh` ID of a declared mesh asset. Every placement's rotated geometry must fit inside the containing space bounds.

A mesh descriptor carries a unique `id`, a canonical `.mesh` resource `key`, finite local-space `bounds`, and ordered `lods`. Bounds can be planar. Each LOD specifies `vertices`, `indices`, and a finite, nonnegative `error` in local meters. LOD 0 has zero error. Errors never decrease and index counts decrease strictly in multiples of three. The payload stores each LOD in most detailed to coarsest order. Each rigid range contains tightly packed little-endian position XYZ, normal XYZ, and UV as eight `f32` values per vertex, followed by little-endian `u32` indices. Use `MeshAsset::range` and `decode_lod` to read and validate a single level. Portal Lab shares one sculpture base across two courtyard placements and an observatory placement. The obelisk has its own mesh in the courtyard.

A base object can reference `base_color_texture`, `normal_texture`, and `metallic_roughness_texture` by texture ID. Each texture descriptor contains a unique ID, key, width, height, and format. The complete mip chain begins at full resolution and ends at one texel, halving each dimension with integer division and a minimum of one. Levels and rows are tightly packed without a header. `TextureAsset::layout` returns its exact byte count and mip-tail ranges.

| Format | Storage | Import and filtering |
|---|---|---|
| `base_color_srgb` | RGBA8 sRGB, `.rgba8` | Straight alpha, filtered with alpha weighting in linear light. |
| `normal_xy` | RG8 unorm, `.rg8` | Positive-Z tangent-space RGB source. Normalize the vector before reducing to XY. Mips average vectors and renormalize. |
| `metallic_roughness` | Linear RGBA8, `.rgba8` | Green contains perceptual roughness and blue contains metallic. Each channel is averaged independently. |

Use `mundus-cook texture <format> <source.png> <destination>` to cook a specific interpretation. Set `tangents: true` on the mesh source for a normal-mapped mesh. The cooker generates MikkTSpace frames per final LOD, splits mirrored frames and preserves skin influences. A tangent-bearing vertex adds four little-endian floats after UV and before skin fields. XYZ is the tangent and W is the Bevy bitangent sign. Regenerate packed worlds and forest geometry manifests from current authored inputs. Forest manifests use version 3 and retain the version 2 recipe syntax.

Portal Lab shares `mosaic` between the courtyard's east jamb and the observatory's near column. The observatory's orrery sun alone uses `solar`.

A portal has a world-unique `id` and endpoints `a` and `b` in distinct spaces. The authored `frame_half_size` describes the structural opening in the surrounding geometry. The positive XY `half_size` describes the traversable rectangle and is at most `frame_half_size` along each axis. Each endpoint and the spawn carry a `space` ID and `pose`. The spawn and both structural frames must fit within the referenced spaces. Each opening is centered in its frame's XY plane with +Z pointing into its space. `Portal::map_pose` applies destination × Y half-turn × inverse(source). `Portal::crossing` tests the traversable rectangle, and `Portal::frame_crossing` tests the structural rectangle. Both return the source intersection and mapped final pose. A segment ending exactly on the plane crosses on the next movement into −Z. Scene readiness and the once-per-frame traversal guard belong to the caller.

An authoring scene may contain a `terrain` record with one uniform XZ sample grid. It uses `origin` in XZ order, positive `spacing`, `dimensions` as sample counts in XZ order, and `samples` in row-major order with X varying fastest. Both axes have at least two samples. Each sample contains finite `height` and categorical `material` as an unsigned 16-bit value. The full grid fits in the space bounds. Each grid intersection is stored once. Adjacent cells and any render tiles sample the same intersections through `Terrain::sample` and `Terrain::sample_position`. The courtyard test seam at Z = 5 uses the sample row at index 16.

`Terrain::surface_at` samples the rendered triangles at a space-local XZ position using the published grid coordinates. It interpolates the height and takes the categorical material from the vertex with the greatest barycentric weight. The first vertex in winding order wins a tie. Each cell uses the NW–SW–NE and NE–SW–SE triangles, with the first triangle used on the shared diagonal.

A cooked scene with terrain carries `terrain_pages` with the same `origin`, `spacing`, and `dimensions`. A space without terrain can omit both fields. The checked scene API rejects a terrain field that conflicts with its index representation. The `terrain/` namespace is reserved for derived pages.

`TerrainLayout` derives pages of 16×16 cells with partial edge pages where needed. Fine pages reproduce the authored triangles. Coarse pages retain the fine perimeter and reduce the interior to a lattice with a stride of four cells. Both levels compute normals from the canonical neighboring samples across page boundaries. Each level's payload stores a little-endian `f32` height, three little-endian `f32` normal components, and a `u16` material for each vertex. The descriptor and level reconstruct XZ positions and indices.

A layout wider than five base pages on either axis requires overview
products. A level k tile covers up to 2^k base pages per axis. The
layout clips tiles at the sample rectangle and enumerates them through
one root. Each overview payload uses the same 18-byte vertex layout.
The canonical boundary takes a sample every 2^(k−1) grid cells and
retains both endpoints. A stitch mask changes the reconstructed
indices on the finer side where the neighbor is one overview level
coarser. A level 1 edge and a base page already share the same sample
step. All variants of a tile share one VFS key and payload.

A scene may contain one `sun`. Its finite, nonzero XYZ `direction` describes the direction the light travels in space-local coordinates. `color` has RGB components in `[0, 1]`. `illuminance` in lux and `shadow_distance` in world units are positive and finite. `shadows` enables shadow maps. Portal Lab uses a shadow-casting outdoor sun and a warm directional light in the observatory.

Each `water_surfaces` entry has an `id`, finite space-local XYZ `vertices`, and one or more upward-facing triangles of zero-based vertex indices. Each triangle must have a positive Y component of its geometric normal. All vertices fit in the space bounds. Water also carries RGB `color` and `opacity` in `[0, 1]`, a finite XZ `flow` vector, and positive finite `wave_scale`. Portal Lab includes an octagonal basin surface and a finite spillway that descends along +Z.

Each `grass_patches` entry has an `id`, finite XZ `min` and `max` ordered strictly along both axes within the space, positive finite `density` per square world unit, and a `u64` `seed`. `blade_height` is a pair of positive finite heights in ascending order and `blade_width` is positive and finite. `color` has RGB components in `[0, 1]`. The `terrain_materials` list accepts any terrain material when empty. Grass placement samples the part of a patch covered by terrain. In the courtyard, the taller grass uses material 2 and the short grass uses material 1. IDs are unique within each space's water and grass collections.

## Read, edit, and cook

Open only the index at runtime with `WorldIndex::from_bytes`. The index requires a `representation` of `authoring` or `cooked`. Runtime accepts either representation. Read a scene on demand at its declared payload key. Decode it with `SpaceScene::from_bytes`, then call `WorldIndex::check_scene` to validate its terrain representation, references, and bounds. Call `SpaceScene::check_in_space` when the caller already has the requested space, index representation, and prepared base and mesh lookups.

`WorldEditor::open` requires an `authoring` index, then loads the editable scenes from a logical-key reader. It applies an optional user layer named by `USER_LAYER_KEY`. The layer's `world` matches the index ID. Each `portals` entry identifies a link by its immutable `id` and includes at least one changed field from `a`, `b` and `half_size`. A changed endpoint contains its `space` and full `pose`. Omitted fields inherit the source index. The editor and cooker validate the merged endpoints and aperture together against the authored `frame_half_size` and both endpoint spaces before reading scenes. The layer�s `placements` use `space`, `id`, and `pose`, and `terrain_samples` use `space`, integer XZ `coordinate`, and `sample`. Duplicate targets, dangling references, invalid values, and read errors other than absence are errors. Both endpoint poses, their space IDs and the aperture can be applied, undone and redone as one command.

A `suns` entry identifies an existing authored sun by its `space` and contains at least one changed field from `direction` (finite, nonzero XYZ) and `illuminance` (positive finite lux). Omitted fields inherit the original sun. A room without an authored sun cannot receive an override. The editor applies direction and illuminance as one undoable command and writes an empty `suns` array when no sun differs from the source. Both cook modes fold the override into the ordinary scene `sun`, preserving the other light fields and all unaffected scene products. Viewer quality lives in the separate `settings/lighting-quality.json` profile.

Each brush stroke visits the grid samples whose published `sample_position` lies within its radius. Height and smooth edits use linear radial falloff. Smooth computes a 3×3 average from the samples before the stroke. Paint assigns the material for the closed disk. Changes outside validated bounds reject the entire stroke. Undo and redo retain in-session changes, and `write_user_layer` writes sparse overrides relative to the original authoring records. The caller owns publication of that file.

`cook_to` accepts a logical-key reader, a staging writer for derived products, and a staging callback for declared binary payloads. It validates the authoring index and optional layer, then applies overrides and emits each cooked scene as compact JSON at its original payload key. It emits terrain pages and required overview tiles individually from the edited source grid. The cooker streams each texture and mesh through the VFS and verifies the declared length. It stages the cooked index last. The cooker holds one decoded scene and builds one page at a time. The editor holds the current map and its in-session history.

`cook_cached_to` passes the product kind, content hash, and compile callback to its cache. Scene hashes cover cooked metadata, the containing space, and the referenced base records and their mesh bounds. Terrain page hashes cover the layout, coordinates, LOD, and only the sample data used by the page, including the height halo for normals. A verified page cache hit skips tessellation. The packed cooker reports reuse separately for scenes, terrain pages, and overview tiles. Both entry points validate source data and stage every declared payload.

`mundus-cook --loose SOURCE DEST [USER_LAYER]` publishes the same logical resources and bytes to a fresh loose VFS root. It builds the snapshot in a sibling staging directory and renames it into place after a successful cook.

### Cooked placement pages

Pass `--placement-pages` to either cook mode to emit placement pages after applying the sparse user layer. The existing world index and full scene remain available to existing consumers. The option reserves the `placement-pages/` namespace for generated resources. The scope component is the lowercase BLAKE3 hex digest of the world ID, a zero byte and the space ID.

When the authoring source contains `settings/packed-placements.json`, a cook with `--placement-pages` validates and preserves the version 1 record. Its `budget` provides packed startup limits for world and room reads, metadata, staged and published bytes, and the numbers of placements, overrides, and rooms. The viewer uses these grants with immutable packed mounts.

The derivative records declare version 1. The index carries terrain and sun, the total placement count, and descriptors ordered by (cell X, cell Z, shard). A separate verified resource carries water and grass when present. Each descriptor supplies a world-space geometry AABB, sorted unique base-object IDs, record count, byte length and payload digest. The cell coordinates are floor(X/256) and floor(Z/256) for the placement origin. Dense cells sort by placement ID and use consecutive shards of at most 1,024 records. Placement identity remains (space ID, placement ID), including when an edit moves it between cells.

Use `PlacementPages::read` with the cooked world index from the same snapshot. It checks the descriptor index and retains the mount for independent reads. The terrain layout and sun are available immediately. Call `read_metadata` for the checked cooked scene metadata, including water and grass, with an empty placement array. `overlapping` uses the geometry bounds, including rotated offset meshes and conservative skin bounds. Pages can overlap across cell boundaries. `read_page` checks the expected length, digest, ownership, record identity and order, cell membership, bounds and dependencies before returning placements. Mesh, skin and texture resources still resolve through the existing world index and VFS.

Each cook builds one page payload at a time from a validated scene. Repeat packed publication reuses unchanged resource bytes. Use the [headless probe](examples/placement_page_probe.rs) to compare full-scene and near-spawn reads, or to compare all paged placements and metadata with the corresponding cooked scene.

## Skinned mesh source and payload

The mesh converter accepts an optional `geometry.skin` with `rig` and one `influences` entry per source vertex. Each influence tuple has four `u16` joint indices and four `f32` weights in [0, 1] summing to one within two float epsilons. All four indices must exist in the palette. A skinned source uses an empty `lod_targets` array. The cooker applies one vertex fetch order to positions, normals, UVs and influences.

The cooked descriptor adds `skin: {"joint_count": N, "rig_bytes": B, "palette_translation_bound": T}`. T bounds every animated joint matrix translation in mesh space, including joints with zero vertex weight. The decoder verifies it against the rig. A skinned mesh has one LOD. Each 56-byte vertex starts with the same 32 bytes as a rigid mesh, followed by the four joint indices and four weights in little-endian order. The index array follows. The final B bytes are a UTF-8 JSON rig. The LOD range covers this entire block. GPU geometry bytes include only vertices and indices.

The rig contains a parent-before-child `joints` array with one root. Each joint has a parent palette index (null at the root) and a rigid local `rest` pose. The inverse of its composed rest transform maps model positions to joint coordinates. A positive finite `duration` in seconds sets the loop period. Each sparse rotation track names a unique `joint` and supplies `keys` with `time` in seconds and unit XYZW `rotation` deltas. Times strictly increase from zero to the duration. Endpoint orientations agree up to quaternion sign. Shortest-arc slerp produces the delta applied after the rest rotation. Untracked joints retain their rest transform. Playback defaults to `{"mode":"synchronized"}`; `{"mode":"spread","seed":42}` derives a stable phase from the seed, space ID and placement ID.

The cooker derives one conservative local envelope for all loop times. For each positive influence, the sum of root-to-joint link lengths and the distance from that joint to the bind vertex bounds its distance from the rig root under any rotation. Nonnegative normalized blending keeps the result within the union's bounding box. The cooker rounds the box outward with room for float arithmetic. Placement validation expands the envelope for float rounding when blending joint matrices in world coordinates. The placement translation plus the palette bound and arithmetic headroom must fit in a finite float.

## Rebuild the texture payloads

The original PNGs are in `data/portal-lab-texture-sources`, outside the loose VFS root. The converter expects sRGB PNG inputs. It preserves the decoded RGBA8 base level and writes smaller levels with box filtering in linear light, weighting color by alpha. It prints the dimensions, mip count, and byte length for the index and validation.

```powershell
cargo run --locked -p mundus-cook -- texture data/portal-lab-texture-sources/mosaic.png data/portal-lab/world/portal-lab/textures/mosaic.rgba8
cargo run --locked -p mundus-cook -- texture data/portal-lab-texture-sources/solar.png data/portal-lab/world/portal-lab/textures/solar.rgba8
```

### Exterior sun horizons

`mundus-cook sun-horizon FRESH_PACK SPACE PAGE_X PAGE_Z BIN_METERS TABLE_BYTES SOURCE_PACK [OVERLAY_PACK ...]` bakes one independently reproducible terrain-cell pack. Use the viewer's exact ordered source mounts, including any packed spawn override. Publication occurs after the bake succeeds.

The version 1 record stores upper exit-height bounds across intervals on the two sun-facing sides, for the authored local-space sun direction. It includes fine and coarse terrain, all overview stitch masks, placement envelopes, grass and water. The source stamp covers every immutable mounted catalog entry outside the reserved `sun-horizon/` namespace. A loose source, changed stamp, changed sun or different cell invalidates the certificate.

Mount the derivative pack after its source packs and enable `ray_irradiance.far_sun` in the viewer config. The default is false. The viewer checks the packed stamp once on its background scene worker and checks the sun, terrain revision, selected domain and source generation on each publication. Missing or invalid entries leave remote sunlight unknown. GPU receipts report `far_terrain_lit` and `far_rigid_lit` after the local obstruction query.

For opaque rigid meshes, `ray_irradiance.rigid_albedo_material` selects one authored base-object ID. The tracer samples UV0 at LOD zero of the current raster mip tail using the prepared material's actual sRGB texture view and filtering sampler. It interpolates the cooked vertex normals for diffuse shading and retains the geometric normal for visibility and ray bias. Only identity UV transforms and an unmodified opaque placement material with a confirmed streaming allocation are eligible. A missing or replaced image, sampler, material or mip withdraws its contribution until the new prepared binding is confirmed. Additional storage holds the selected mesh's indexed corner attributes. The raster and tracer share the image allocation.

Each render frame checks the selected material after GPU asset preparation and before uploading per-view irradiance uniforms. A rejected generation immediately loses its coverage. Baked probes and other owners keep their existing cluster indices. If the selected caster uses changed culling, a parallax depth map, or transmission, rays hitting it return unknown for both diffuse and sunlight visibility.

The CPU reference example `check_ray_albedo` reads a recorded triangle and barycentric coordinates from the mounted mesh, the original RGBA8 mip payload, placement pose, base tint and sun. Run it with `PLACEMENT_ID ORIGINAL_MIP TRIANGLE BARY_U BARY_V PACK [OVERLAY ...]` for the captured spawn cell.
