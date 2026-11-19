---
name: meshoptimizer
description: Optimize or simplify meshes, generate LODs, integrate the Rust meshopt crate or native meshoptimizer, and use meshopt codecs or gltfpack while preserving asset semantics. Use for meshoptimizer/meshopt APIs, vertex remapping, mesh compression, meshlets, and glTF mesh optimization; not for general renderer or ECS design.
---

# Meshoptimizer

Adapted from the community skill in `akillness/jeo-skills`; this is not an official meshoptimizer skill. See [provenance](references/source.json) and [MIT license](../../../agent-skills-licenses/jeo-skills.txt).

## Start with the actual project

Read the relevant manifest, lockfile, mesh layout, importer/exporter, and runtime consumer. Identify the requested operation, input/output assets, material/draw boundaries, and attributes that must survive it.

Use the project's resolved `meshopt` version and native backend. The revisions in the reference are documentation snapshots, not required dependencies or an instruction to upgrade. Read the matching API before generating code; C API names are not automatically Rust API names.

Meshoptimizer performs CPU-side geometry processing. It does not prescribe an engine, renderer, streaming design, or content format. Forking or adapting a dependency is a valid implementation choice.

## Rust integration

The `meshopt` crate from `gwihlidal/meshopt-rs` wraps native meshoptimizer. Check its features, vendored backend, platform/toolchain requirements, and error contracts in the selected version.

Use plain, explicitly laid-out vertex data for byte-oriented APIs. Generic Rust types containing ownership or pointers are not interchangeable with GPU vertex records. Check byte sizes, offsets, strides, index bounds, counts, lifetimes, and initialized padding; `repr(C)` alone does not initialize padding.

For separate vertex streams, generate one remap and apply it consistently to every stream and the indices. Consult the [Rust API mapping and asset constraints](references/upstream.md) when implementing this path.

## Optimization and LODs

A conventional triangle-mesh pipeline is indexing/deduplication, cache optimization, optional overdraw optimization, vertex-fetch optimization, quantization, then filtering/encoding as required. Adapt the sequence to the asset contract and measure the result.

- Deduplicate using every attribute that distinguishes vertices. Equal positions do not imply equal UVs, normals, skin weights, or morph targets.
- Respect material/draw partitions and order-dependent rendering. Keep per-triangle metadata aligned with triangle reordering.
- Remap positions, normals, tangents, all UV/color channels, joint indices/weights, all morph deltas, and application-owned vertex mappings together.
- For LOD generation, choose a target error as well as a triangle target. Preserve seams, boundaries, required attributes and material partitions; the requested ratio may not be attainable.
- Re-optimize the actual LOD output and record its measured error/count. Check representative skinned poses and morph weights when the asset deforms.
- Use meshlets only when the requested renderer path consumes them. They are optional and do not imply virtual geometry.

Overdraw optimization can trade vertex-cache efficiency for fewer shaded fragments; evaluate it on the target workload. Keep costly compilation work in the project's chosen content-build or caching path, with runtime work driven by the actual requirement.

## Codecs and gltfpack

Separate geometry loss from encoding: quantization and simplification may be lossy; the vertex codec itself preserves its input bytes. The triangle index codec may rotate triangles; use the appropriate sequence path if exact index order or provoking vertices matter.

Validate round trips with the runtime's actual decoder and supported format version. This interoperability check does not require retaining obsolete versions of the project's own schemas.

Before gltfpack conversion, inventory nodes, materials, skeletons, animations, morph targets, custom attributes/extensions, and record identifiers. It can merge, remove, reorder, quantize, or resample data. Preservation flags cover specific supported cases, not arbitrary application metadata. Write a distinct derived output and compare the inventory.

For glTF compression or compressed textures, verify support in the exact consumer. Do not infer Bevy loader support from a Three.js example. Keep authoritative application records independent of incidental vertex/node indices.

## Verify the changed behavior

Use representative fixtures covering the affected risk: seams, multiple materials, unused vertices, skinning/morphs, malformed compressed input, or custom metadata. Check bounds, winding, attribute alignment, actual counts/errors, decoder behavior, and rendered appearance where relevant.

For performance claims, record the input, versions, build profile, hardware, baseline, output size, processing/decode time, and the runtime metric being improved. A successful build or a smaller file does not establish faster frame times. Run the checks needed for the change, then report the evidence and remaining limitations.

Read [technical reference](references/upstream.md) for API anchors, preservation details, and primary documentation.
