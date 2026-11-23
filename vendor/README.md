# Bevy PBR

The workspace selects `vendor/bevy_pbr` through its Cargo registry patch. This is Bevy PBR 0.20.1 from upstream revision `a0577b5c6a7b208719dd761c5c6a7a539e472a97`. The registry archive SHA-256 is `1138d6ed9bbcc43a4d83878062869c20d4292f1112b177acfc1a20cf6ae14f3e`. The import includes the published source, normalized manifest, upstream README, VCS provenance and both upstream licenses. [Upstream repository](https://github.com/bevyengine/bevy/tree/a0577b5c6a7b208719dd761c5c6a7a539e472a97/crates/bevy_pbr)

`base_specialize` first looks up the complete material pipeline key and canonical vertex layout in Bevy's shared pipeline cache. Hits return the existing pipeline ID. Misses continue into the upstream specialization path. The neighboring `prepass_specialize` uses the same lookup pattern for its own cache.

`StaticMeshInstances` opts one opaque, rigid standard-material mesh into multiple native PBR instances. Its transforms are local to the entity. Callers provide enclosing bounds, check device capacity and select direct drawing on each camera and shadow view. The component requires `NoAutoAabb` and `NoAutomaticBatching`. Extraction keeps the full main-entity generation, and render preparation encodes standard mesh uniforms with the current material slot and mesh metadata. The regular main, portal and shadow draw commands bind this model buffer and draw its instance count when ready. The render-world `StaticMeshInstanceBuffers` reports prepared counts for exact meshes and total instance storage bytes. Validate both indexed and non-indexed meshes, room retirement, LOD replacement and portal/shadow readbacks when updating these hooks.

To inspect the local source delta, compare against the pristine source tree from the registry import.

```sh
git diff 50090c3101580e6b644b57e98f4ec006faa45a90 HEAD:vendor/bevy_pbr/src
```

When upgrading Bevy, verify the new published archive against its registry checksum, import the upstream files as a separate commit, and check whether upstream already performs this lookup. If the local change is still needed, reapply it to the verified source and record the new upstream revision, checksum and pristine tree here. Validate the locked ordinary and Tracy builds, then repeat the horizon flight and portal readbacks.

# Bevy Core Pipeline

The workspace patches Bevy Core Pipeline 0.20.1 from the same
upstream revision as Bevy PBR. The pristine archive checksum,
VCS metadata and licenses are in [the vendored crate](bevy_core_pipeline/UPSTREAM.md).

The early forward and deferred prepasses expose an opt-in timing
hook at their actual attachment boundaries. Mundus uses the hook to
compare normal-on and normal-off variants on scratch attachments
before the stock prepass records. The ordinary path keeps its own
queues and attachments. When updating the fork, verify the paired
attachment, draw and submission receipts with `-InclusiveAo`.

# Exterior renderers

- `bevy_wilderness` is based on revision `324ef095dd759e49ad4f0c3431a6892584760d4d`. Its streamed terrain plug-in uses the upstream grid builder and terrain shader on indexed, independently resident pages. [Upstream source](https://github.com/stevesloan/bevy_wilderness/tree/324ef095dd759e49ad4f0c3431a6892584760d4d)
- `bevy_water` 0.20.0 is based on revision `8968963c40cd011fa6c85cffc2ce508b8545b017`. Its water material renders finite authored surfaces. The published crate SHA-256 is `ca0ac215ef93ff22443af4e0102853ebc3214f9c0a1c14689b3ee628127b8f2`. [Upstream source](https://github.com/Neopallium/bevy_water/tree/8968963c40cd011fa6c85cffc2ce508b8545b017)
- `bevy_grass` 0.20.6 is based on revision `6e93deb85e623bcbd2b0212ba11e22c893f4446b`. Its GPU pass renders fields from authored placement data. The published crate SHA-256 is `54ff7d7dec21b801fc3a147e4005448b6c011d7142045d9e57af8e4ed1929b07`. [Upstream source](https://github.com/GEMI/bevy-grass/tree/6e93deb85e623bcbd2b0212ba11e22c893f4446b)

The viewer uses these path dependencies with the workspace's Bevy version and patches. Check each fork's provenance when updating it. Verify the ordinary and Tracy builds, then rerun the horizon flight, portal views and terrain editor round trip.

The streamed Wilderness surface sets `MATERIAL_HANDLES_SSAO` on its forward material shader. Bevy's material input leaves the screen-space visibility for the terrain lighting function, which samples it once after resolving the terrain albedo. This uses the existing view texture and the terrain's displaced depth and normals. Streamed terrain uses Bevy's contact ray for eligible directional lights and rejects point depth samples on the receiving triangle's projected plane. The terrain ray starts at the rasterized fragment and uses the actual main-pass viewport. `tools/verify_terrain_contact.py` checks the smooth-slope and independent-blocker cases.

Half-resolution VBAO uses the native depth mip chain and normal attachment. Each 2×2 tile stores one visibility sample together with the selected pixel's RGB10 normal, reversed depth and location. Reconstruction weights four neighboring samples by depth, normal and position and publishes the ordinary full-size visibility texture. The new path uses 19,350 evaluation workgroups at 3440×1440, compared with 77,400 for full resolution. Its pass costs require labelled native captures including prepass and receiver shading. `tools/verify_half_vbao.py` checks packed normals, thin foreground selection, spatial variation and guide rejection.
