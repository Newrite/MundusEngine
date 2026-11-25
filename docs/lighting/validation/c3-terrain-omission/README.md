# Held main C3 terrain omissions

The version-1 VFS policy enables conservative omission of rigid opaque stock main C3 draws hidden by current terrain. It keeps the stock attachment and projection, current caster LODs and phase order, and all alpha-mask commands. It runs on a stable direct primary fourth cascade. A view already committed to a cached directional source continues through that source's normal traversal.

Mount `settings/c3-terrain-omission.json` in the world VFS.

    {"version":1,"enabled":true}

An absent or disabled record keeps stock. An enabled record needs `static_shadow_lod` settings. No quality preset enables this feature.

The private seed uses the current stock terrain prefix and up to one 16 MiB D32 layer plus 16 MiB readback. The seed waits 500 ms for a stable view and allocation. It bounds elapsed seed admission at 2 ms, charged terrain inputs at 1 MiB and indices at 1,048,576. The worker reads the seed and constructs a minimum-depth hierarchy. Ordinary stock traversal supplies up to 768 candidate groups per frame with a 400 µs admission allowance and at most 64 MiB of charged candidate inputs. The last item can pass the deadline. Allowances cover the charged work. GPU timestamps and physical memory peaks require separate receipts.

Before omitting a draw, the current traversal must physically issue its mandatory terrain prefix. Each nominated group must still match its exact pose allocation, bounds provenance, effective mesh, index range and rigid stock depth-only pipeline. Every pixel of each conservatively projected member bound must be behind the terrain. An incompatible view, incomplete prefix or rejected draw uses stock for that work. The linked mirror remains independently owned.

## Verification

Use the exact native release and the frozen PostPair Coastal configuration for A1/A2/B/R/P. A1/A2 mount no policy. B must omit the historically observed opaque 3,919 draws and 35,632,266 indices in the fixed view while matching all D32 words. R revokes the current nominated groups at the readback frame. P withholds a mandatory terrain receipt on that frame. Both issue full stock draws. Verify moving/cut frames separately. The archived 7,156-group run includes masked omissions and has a different scope.

See the integration receipt under `artifacts/lighting/recovery/c3-terrain-omission/terrain-opaque-main-ebaaa62` for the pinned launcher and reducer. Run the viewer tests filtered by `c3_terrain_omission`, `terrain_omission` and `geometry::shadow::tests`, and the vendored PBR test `opaque_depth_proof_requires_the_exact_stock_program_and_raster`.
