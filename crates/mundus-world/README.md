# World records and authoring

Mount `data/portal-lab` as the loose authoring root. Portal Lab is an original two-space map with a cool stone courtyard, a warm observatory, and a single bidirectional opening at `courtyard-observatory`. From the spawn, move along −Z through the courtyard opening. The observatory opens toward +X. Its near column partly occludes the orrery as the view moves laterally.

## Version 1 resources

| Logical key | Record fields |
| --- | --- |
| `world/portal-lab/index.json` | `version`, `representation`, world `id`, `spawn`, `spaces`, `portals` |
| `world/portal-lab/spaces/courtyard.json` | `version`, `space`, `placements`, `terrain` |
| `world/portal-lab/spaces/observatory.json` | `version`, `space`, `placements`, `terrain` |
| `world/portal-lab/edits.json` | `version`, `world`, `portals`, `placements`, `terrain_samples` |

Every record root declares `version: 1`. Readers reject other versions and unknown fields. Resource names are canonical relative paths with lowercase ASCII components. A space has its own `id`, `scene` payload path, and axis-aligned `bounds` with finite, strictly increasing XYZ `min` and `max`. Space IDs and resource paths are each unique within the world. Resource paths cannot conflict as files and directories. Use record IDs matching `[a-z0-9][a-z0-9_-]*`.

A pose has finite XYZ `translation` and XYZW `rotation` in the space's local coordinates. Quaternion length squared must be within 0.0001 of one. A placement has an `id` unique inside its space, `pose`, RGB `color` with components in `[0, 1]`, and `primitive`. Primitive shapes use the `shape` tag and positive finite dimensions. `box` carries full XYZ `size`, `sphere` carries `radius`, and `cylinder` carries `radius` and full Y-axis `height`. Every placed primitive must fit inside its space bounds.

A portal has a world-unique `id` and endpoints `a` and `b` in distinct spaces. The authored `frame_half_size` describes the structural opening in the surrounding geometry. The positive XY `half_size` describes the traversable rectangle and is at most `frame_half_size` along each axis. Each endpoint and the spawn carry a `space` ID and `pose`. The spawn and both structural frames must fit within the referenced spaces. Each opening is centered in its frame's XY plane with +Z pointing into its space. `Portal::map_pose` applies destination × Y half-turn × inverse(source). `Portal::crossing` tests the traversable rectangle, and `Portal::frame_crossing` tests the structural rectangle. Both return the source intersection and mapped final pose. A segment ending exactly on the plane crosses on the next movement into −Z. Scene readiness and the once-per-frame traversal guard belong to the caller.

The optional `terrain` is one uniform XZ sample grid per space. It uses `origin` in XZ order, positive `spacing`, `dimensions` as sample counts in XZ order, and `samples` in row-major order with X varying fastest. Both axes have at least two samples. Each sample contains finite `height` and categorical `material` as an unsigned 16-bit value. The full grid fits in the space bounds. Each grid intersection is stored once. Adjacent cells and any render tiles sample the same intersections through `Terrain::sample` and `Terrain::sample_position`. The courtyard test seam at X = 6 uses the sample column at index 3.

## Read, edit, and cook

Open only the index at runtime with `WorldIndex::from_bytes`. The index requires a `representation` of `authoring` or `cooked`. Runtime accepts either representation. Read a scene on demand at its declared payload key. Decode it with `SpaceScene::from_bytes`, check its `space` against the requested space ID, then call `WorldIndex::check_scene` for reference and bounds validation.

`WorldEditor::open` requires an `authoring` index, then loads the editable scenes from a logical-key reader. It applies an optional user layer named by `USER_LAYER_KEY`. The layer's `world` matches the index ID. Its `portals` entries use `id` and `half_size`, `placements` use `space`, `id`, and `pose`, and `terrain_samples` use `space`, integer XZ `coordinate`, and `sample`. Duplicate targets, dangling references, invalid values, and read errors other than absence are errors. Aperture edits adjust the traversable rectangle within the authored structural frame.

Each brush stroke visits the grid samples whose published `sample_position` lies within its radius. Height and smooth edits use linear radial falloff. Smooth computes a 3×3 average from the samples before the stroke. Paint assigns the material for the closed disk. Changes outside validated bounds reject the entire stroke. Undo and redo retain in-session changes, and `write_user_layer` writes sparse overrides relative to the original authoring records. The caller owns publication of that file.

`cook_to` accepts a logical-key reader and a staging writer. It validates the `authoring` index and optional layer, applies the overrides to each scene individually, and emits that scene as compact JSON at its original payload key. It emits the `cooked` index last. Publish the staged output only after a successful return. The cooker holds a single decoded scene at a time. The editor holds the whole current map and its in-session history.

`cook_cached_to` additionally accepts a cache that receives a scene content key and a compile callback. The cache returns a verified product for that key or calls the compiler to produce it. The BLAKE3 key covers the scene's original bytes, expected space ID, payload path and bounds, canonical scene overrides, and product and record revisions. Both cooker entry points validate and emit the index on every run.
