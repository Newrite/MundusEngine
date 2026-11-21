# Coastal crown intermediate LOD

This asset experiment targets the folded, explicitly double-wound foliage cards emitted by `tools/build_coastal_highlands_assets.py`. It validates the fan topology and the rectangular UV island on each card. It projects the four authored corners onto the same two triangles used for a planar spray. All four positions, UVs, the base edge where the stem meets the card, and both windings survive. The new normal follows the card plane. The report measures the maximum front-face normal change.

The new authored tier follows LOD0. The former LOD1 and LOD2 move to slots 2 and 3. Each existing tier must reproduce the mounted descriptor and payload bytes exactly. The tool runs the normal mesh cooker, compares those bytes, writes both control and candidate as three-key VFS packs, then remounts them above the original pack and decodes every tier. Both packs override the world index and the two crown meshes. Other resources resolve from the base mount.

```powershell
$target = 'F:/MundusEngine/target/coastal-authored-lod-cook'
$assets = 'F:/MundusEngine/local-data/coastal-highlands'
cargo build --locked --offline -p mundus-cook --bin mundus-cook --example crown_lod --target-dir $target -j 2
& "$target/debug/examples/crown_lod.exe" "$assets/dcc-continental-final" "$assets/pack-continental-grounded" "$target/debug/mundus-cook.exe" 'F:/MundusEngine/artifacts/rtgi-120/coastal-crown-lod'
```

The last argument must be a fresh output directory. For a paired viewer route, append `--pack BASE_PACK --pack OUTPUT/A-pack` or `--pack BASE_PACK --pack OUTPUT/B-pack` with identical viewer settings. Policies that address numeric LOD slots must account for the inserted tier when interpreting the result.

## Error and coverage

The structural certificate bounds both directions at the same UV over the whole card. Each point on the old and new triangles has an affine interpolation residual bounded by the largest residual of their vertices. The common affine map uses three retained corners. The bound includes the fourth corner's rounding residual and rounds upward to the next representable f32. A separate triangle BVH samples vertices and face centroids in both directions against each target surface to measure geometric error, including the old LOD1.

The CPU oracle uses the packed RGBA8 mip chain, the authored alpha cutoff, front faces, orthographic projection and 4×4 subpixel samples. The projected LOD0 tree fits 4, 8, 16 or 32 pixels on its longer dimension, with extra canvas around the reference to measure any overshoot. Eight yaw angles and two elevations give 16 views per size. Alpha is tested with fixed mip0 as well as trilinear filtering using UV derivatives at the requested output resolution. Empty mask unions have undefined IoU and are excluded from worst-view IoU. Per-view sample counts remain in the report.

`report.json` includes crown coverage, whole-tree coverage with either baseline stem LOD, visible stem coverage after comparing stem and crown depth, per-mip flat atlas occupancy, and the actual frozen descriptors and hashes. The silhouette PNGs show the 32-pixel trilinear result with the LOD0 stem, enlarged three times. The columns run clockwise in 45° yaw increments. The upper and lower three rows show −10° and +25° elevation. Within each group, rows are original LOD0, the new tier, and former LOD1.

When a proposed view has lower crown IoU than the former LOD1, a second PNG shows the accepted alpha-test samples in those views. Columns follow the observation order in the report. Rows show LOD0, the new tier, and former LOD1. Each colored square is one of the 16 alpha tests per display pixel.

The oracle measures geometry and coverage. Native viewer captures are required to assess temporal transitions, lighting, texture residency, and frame time.
