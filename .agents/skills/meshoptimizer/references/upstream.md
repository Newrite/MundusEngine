# Meshoptimizer technical reference

This reference adapts the community skill for Rust and content pipelines. It is documentation, not a preflight, build result, or benchmark.

## Revision anchors

| Component | Reference snapshot | Role |
|---|---|---|
| Community skill: [akillness/jeo-skills](https://github.com/akillness/jeo-skills/tree/f2ce858a53ec21d7df42745878589898280634f9/.agent-skills/meshoptimizer) | `f2ce858a53ec21d7df42745878589898280634f9` | Adapted source, MIT |
| Native library: [zeux/meshoptimizer](https://github.com/zeux/meshoptimizer/tree/f0a684f11ead064e176775c9b796f82a55910e92) | `f0a684f11ead064e176775c9b796f82a55910e92` | Native algorithms and codecs |
| Rust crate `meshopt`: [gwihlidal/meshopt-rs](https://github.com/gwihlidal/meshopt-rs/tree/67c589e166a41be6f7e1e41360ecd7cb02f0b9c9) | `67c589e166a41be6f7e1e41360ecd7cb02f0b9c9` | Rust wrapper reference; manifest declares 0.7.0 |

These pins make the reference reproducible. Use the project's `Cargo.lock`, manifest, selected features, patches, and vendored sources to determine its real API. The Rust wrapper snapshot is independent of the native documentation snapshot; do not assume their native revisions match.

Primary documentation:

- [Native README: algorithms, pipeline, error limits, codecs](https://github.com/zeux/meshoptimizer/blob/f0a684f11ead064e176775c9b796f82a55910e92/README.md).
- [Native public header: exact parameter contracts](https://github.com/zeux/meshoptimizer/blob/f0a684f11ead064e176775c9b796f82a55910e92/src/meshoptimizer.h).
- [gltfpack usage, extensions, preservation options](https://github.com/zeux/meshoptimizer/blob/f0a684f11ead064e176775c9b796f82a55910e92/gltf/README.md).
- [JavaScript/WASM modules](https://github.com/zeux/meshoptimizer/blob/f0a684f11ead064e176775c9b796f82a55910e92/js/README.md).
- [Rust remapping implementations](https://github.com/gwihlidal/meshopt-rs/blob/67c589e166a41be6f7e1e41360ecd7cb02f0b9c9/src/remap.rs), [optimization implementations](https://github.com/gwihlidal/meshopt-rs/blob/67c589e166a41be6f7e1e41360ecd7cb02f0b9c9/src/optimize.rs), and [module exports](https://github.com/gwihlidal/meshopt-rs/blob/67c589e166a41be6f7e1e41360ecd7cb02f0b9c9/src/lib.rs).
- [Rust package manifest](https://github.com/gwihlidal/meshopt-rs/blob/67c589e166a41be6f7e1e41360ecd7cb02f0b9c9/Cargo.toml). This snapshot uses a native build; do not treat the FFI wrapper as a pure Rust implementation.

## Rust API map

The following names are verified in the wrapper snapshot above. Check signatures and contracts in the project's selected version instead of copying a current-version signature into an older crate.

| Operation | Rust entry points / modules | Key contract |
|---|---|---|
| Binary vertex deduplication | `generate_vertex_remap`, `generate_vertex_remap_multi` | Produce an old-to-new map; all distinguishing streams participate in equality. |
| Apply vertex/index map | `remap_vertex_buffer`, `remap_index_buffer` | Apply the same map to indices and every vertex stream. |
| Vertex-cache ordering | `optimize_vertex_cache`, `optimize_vertex_cache_in_place` | Optimize each draw range separately. |
| Fetch ordering, one stream | `optimize_vertex_fetch` | Also rewrites indices; unsuitable as a standalone operation on only one of several streams. |
| Fetch ordering, many streams | `optimize_vertex_fetch_remap` plus remapping functions | Inspect count/remap behavior for unused vertices in the selected wrapper. |
| Optional overdraw ordering | `optimize_overdraw_in_place` | Input is cache-optimized; threshold controls allowed cache tradeoff. |
| LODs, codecs, meshlets, analysis | `simplify`, `encoding`, `clusterize`, `analyze` modules | Verify the chosen operation's availability and exact contracts. |
| Position access and stream descriptions | `VertexDataAdapter`, `VertexStream` | Byte layout, live backing storage and valid ranges remain essential. |

A wrapper that accepts generic `T` can still perform raw native byte copies. Do not pass owning types such as `String` or `Vec` as vertex elements. Prefer arrays of primitive values or an explicitly verified plain-data representation. Byte equality includes padding; avoid uninitialized padding and accidental dependence on it.

For each remap, distinguish source vertex count, unique/referenced output count, index count, and remap-table length. Check sentinel handling for unused vertices. Do not infer that these counts are interchangeable from a convenient `Vec` return type.

## Preserving asset meaning

Deduplication changes identity. Position-only equality is appropriate only for a deliberately position-only product. A render mesh can have coincident vertices with different UV seams, hard normals, material use, skin influences, or morph deltas.

All vertex-indexed data follows both the deduplication map and the later fetch-order map. That includes sparse morph target indices, collision/editor correspondence maps, or external vertex references if the project uses them. If external data cannot be remapped, preserve the required identity instead.

Triangle reordering is separate from vertex reordering. Remap per-triangle records and preserve draw/material ranges. Review order-dependent blending and flat-shaded/provoking-vertex behavior. Do not apply an opaque-triangle optimization blindly to a draw whose semantics depend on order.

Application record IDs, resource paths, armor slots, and logical attachments belong to the application's data model. Preserve their links through conversion explicitly; optimized mesh positions or glTF node ordering are not durable record keys.

## Simplification and LODs

Choose the error measure and units, target count, attribute weights, locked borders/vertices, and partition policy from the asset's needs. Attribute-aware simplification and constrained boundaries can protect visual features but limit achievable reduction. A target count is a request, not proof of output quality.

Check whether an API only changes triangle connectivity or also updates vertices/attributes. Preserve skin/morph data accordingly and measure deformation at representative poses and morph weights, not just in the bind pose. Recompute or validate dependent bounds and any derived normal/tangent data that the selected operation changes.

Terrain and separately cooked neighboring tiles need an explicit shared-edge policy if they are simplified independently. Meshoptimizer does not by itself define that policy, a terrain representation, or a streaming scheduler.

Meshlets are a separate optional product. Pick vertex/triangle limits and culling bounds for the actual renderer. Do not add a meshlet hierarchy, mesh shaders, or virtual geometry merely because the library exposes related functions.

## Encoding and consumer support

Vertex encoding is lossless relative to its input representation; quantization, filters that reduce precision, and simplification can alter that representation. Document where loss enters the pipeline.

The triangle codec may rotate a triangle's vertices while preserving its winding. Exact index sequences or provoking-vertex conventions may need the sequence codec. Verify on a fixture that exercises the actual contract.

The encoder's output version must be understood by the selected decoder. Check decode failures and buffer sizing before consuming bytes. Do not equate an extension name in an asset with verified loader support. The project's own schema-version policy is separate from third-party codec interoperability.

For direct JavaScript/WASM integration, check `MeshoptDecoder.supported`, await readiness, and validate count, stride, output capacity, and filter agreement. These checks do not configure a glTF loader automatically.

## gltfpack preservation

Inspect the installed tool's help and matching documentation before choosing options. In the pinned reference:

- `-kn` and `-km` retain supported named-node/material use cases.
- `-ke` retains supported extras; it does not preserve arbitrary custom extensions or every application relationship.
- `-noq` disables quantization when the consumer or fidelity requirement calls for it.
- `-c` / `-cc` produce compressed output requiring the appropriate decoder support.

gltfpack may merge meshes, prune nodes, reorder data, quantize geometry, and resample animations. Unsupported attributes/extensions may be discarded. Inventory custom metadata and compare a derived output before integrating it. Check the actual Bevy asset loader if Bevy is the consumer; browser-engine support is not evidence of Bevy support.

## Evidence

For geometry work, report source/output counts, bounds, error, seam/material preservation, relevant skin/morph checks, and representative rendered comparisons. For performance work, distinguish build/cook time, decoding CPU time, memory, upload cost, and GPU/frame time. Use the changed path's real workload; neither library name nor compilation proves a speedup.

The bundle includes no implementation source, executable, preflight script, install hook, or benchmark claim. [Source inventory](source.json) records the adaptation and omitted upstream skill files.
