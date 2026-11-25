# Held main C3 terrain omissions

The version-1 VFS policy enables conservative omission of rigid opaque stock main C3 draws hidden by current terrain. It keeps the stock attachment and projection, current caster LODs and phase order, and all alpha-mask commands. It runs on a stable direct primary fourth cascade. A view already committed to a cached directional source continues through that source's normal traversal.

Mount `settings/c3-terrain-omission.json` in the world VFS.

    {"version":1,"enabled":true}

An absent or disabled record keeps stock. An enabled record needs `static_shadow_lod` settings. No quality preset enables this feature.

The private seed uses the current stock terrain prefix and up to one 16 MiB D32 layer plus 16 MiB readback. The seed waits 500 ms for a stable view and allocation. It bounds elapsed seed admission at 2 ms, charged terrain inputs at 1 MiB and indices at 1,048,576. The worker reads the seed and constructs a minimum-depth hierarchy. Ordinary stock traversal supplies up to 768 candidate groups per frame with a 400 µs admission allowance and at most 64 MiB of charged candidate inputs. The last item can pass the deadline. Allowances cover the charged work. GPU timestamps and physical memory peaks require separate receipts.

Before omitting a draw, the current traversal must physically issue its mandatory terrain prefix. Each nominated group must still match its exact pose allocation, bounds provenance, effective mesh, index range and rigid stock depth-only pipeline. Every pixel of each conservatively projected member bound must be behind the terrain. An incompatible view, incomplete prefix or rejected draw uses stock for that work. The linked mirror remains independently owned.

## Verification

Use the same release viewer, Coastal mounts, settled camera pose, sun and raster settings. Capture stock A1 and A2 without the VFS record and B with the enabled record. Require matched complete primary C3 D32 and physically issued omission of the nominated opaque commands. Keep masked work and the linked mirror's own path in the comparison. A change in candidate counts alone establishes no omitted work.

Use a separate capture for each forced fallback. Set **MUNDUS_C3_TERRAIN_OMISSION_REVOKE=1** for a group revocation and **MUNDUS_C3_TERRAIN_OMISSION_REJECT_PREFIX=1** for a missing required terrain writer. Both cases must issue the affected stock work. Exercise turns and cuts separately. The [terrain omission probe](../../../../crates/mundus-viewer/src/render/shadow_lod/depth_probe/terrain_omission.rs) defines the trace and failure controls. Keep receipt collection separate from quiet measurements.

Run the viewer tests filtered by **c3_terrain_omission**, **terrain_omission** and **geometry::shadow::tests** and the vendored PBR test **opaque_depth_proof_requires_the_exact_stock_program_and_raster**.
