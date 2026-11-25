# Coastal far forest geometry

The 128 m forest tier uses packed LOD2 for crowns. Opaque assets can author an `opaque_128_components` count to cook a 128 m derivative from the same LOD2 donor. The Coastal recipe retains one fewer opaque trunk component and keeps the tallest stem. The far geometry pack supplies one shared mesh series for each crown or trunk. Its manifest maps 256 m, 512 m, and 1024 m to authored LOD3, LOD4, and LOD5. For assets with a 128 m derivative, that variant occupies the first range in the mesh body. Consumers use the manifest's local variant index. Each ordinary mesh keeps its original key and LOD2 pin. The 128 m derivative and 1024 m tier need native optical acceptance.

The native cooker resolves each selected rigid donor against the effective packed world. It identifies complete crown cards by welded position and UV, checks their reverse-wound faces, and keeps both sides together. Trunks retain their tallest opaque stem component. The nested selection gives priority to relative silhouette coverage across eight azimuths at two pitches, using each current crown atlas and mask cutoff. Meshoptimizer compacts the selected source corners and indices. The output retains the original UVs, normals, oriented triangles, base color, alpha mode, texture reference and enclosing source AABB.

## Regenerate and load

Use the repository release tools and fresh output directories. The authored component counts and all source, analysis, staging and publication grants are in `data/coastal-forest-lods/settings/forest-far-lods.json`.

```powershell
$proof = 'artifacts/coastal-forest-geometry-v2'
New-Item -ItemType Directory -Path $proof
& target/release/mundus-pack.exe pack data/coastal-forest-lods "$proof/recipe-pack"
$inputs = @(
    'target/cooked-placement-pages/coastal-pack',
    'artifacts/rtgi-120/far-sun-runtime/spawn-pack',
    'artifacts/rtgi-120/sun-horizon-wide/union-pack',
    "$proof/recipe-pack"
)
& target/release/mundus-cook.exe forest-lods "$proof/far-pack" settings/forest-far-lods.json @inputs
```

Mount the far pack after the matching authored packs. The version 2 recipe and manifest must be generated with matching tools. Regenerate any previously packed recipe and derived geometry together. The private geometry cache uses the recipe format version in its directory name. The manifest is `forest-geometry/coastal-highlands/forest-far/index.json`. It describes the standard rigid `MeshAsset` payloads, tier mapping, original donor and material fingerprints, exact texture and mesh body receipts, conservative bounds, and probe evidence. A tier consumer resolves these from the same VFS, verifies its current donor and material closure, and uses the declared local mesh range. The derived pack contains twelve shared mesh blobs and the manifest. Instance rows come from the existing spatial packet.

`ForestGeometry::open` reads only the bounded manifest and recipe records. It checks the effective source mesh, material, texture, and derived mesh identities from the packed catalogs. Mount the current authored recipe pack along with the derived pack. If the manifest is missing, the profile is unavailable. If a source mesh, material, texture or recipe changes, cook a fresh derived pack against those effective mounts. Consumers retain their existing ready coverage while a new tier is unavailable.

The viewer's shared mesh stream accepts exact base and spatial level bindings from the profile. A packet bucket can reuse its poses and material after each represented base matches the packet's source and agrees on the derived binding. The consumer submits the union of current and preparing tiers across views. The stream publishes one handle per tier after VFS read, decode and render acknowledgement. Views retain old tiers through an acknowledged transition and release their handles on withdrawal. A required ordinary coarse read can reclaim the optional forest allocation. The view must drop a revoked handle and return to ready ordinary coverage. This interface leaves camera selection to the coverage owner.

The normal spatial runtime resolves opaque 128 m candidates and higher tiers using the same shared mesh stream. It keeps the current ready coverage until the proxy mesh and its ordinary material are both ready. A packet bucket whose effective bases do not agree on an opaque 128 m binding uses its authenticated LOD2 mesh.

For the single-node startup transaction fixture, set `main_view.parent_geometry` in the packed `settings/forest-node-packets.json` record. For Coastal use `{"profile":"forest-far","recipe":"settings/forest-far-lods.json","metadata_bytes":131072}` and mount the matching recipe and derived packs. The fixture's four 128 m children use the authenticated LOD2 bucket meshes. The parent selects the current LOD3 variants. Both use the same CPU pose allocation with separately charged GPU model bindings. The view keeps ordinary source or a ready child frontier while the parent is pending, and verifies source readiness before completing an inward return. Omitting `parent_geometry` selects the same-mesh overlap fixture.

For Coastal `[33,19]`, the full 1702-row packet predicts 703,038 index references in the LOD2 children and 458,514 in the LOD3 parent from the packed asset counts. This viewer path retains source candidates during overlap. Physical receipts and matched view captures establish the realized work and transition appearance.

## Registry checks

With the prepared packs above, run the reader test to check current catalog identities, exact levels and rejection after a packed texture or mesh override. Run the viewer tests against the current expanded Coastal pack containing the cooked forest recipe and geometry. They check worker admission, shared allocation and reuse after a simulated render acknowledgement.

```powershell
$env:MUNDUS_COASTAL_INPUTS = (Get-Location).Path
$env:MUNDUS_FOREST_FAR_PACKS = (Resolve-Path $proof).Path
cargo test -p mundus-world forest_geometry_reopens_current_packed_variants -- --ignored
$env:MUNDUS_FOREST_ADMISSION_PACK = (Resolve-Path .worktrees/unified-residency-corpus/local-data/goal-02/expanded-v8/pack).Path
cargo test -p mundus-viewer geometry::forest::tests -- --ignored
```

## Opaque canopy caster

The `forest-canopy` cook reads the current forest tier and its authenticated 256 m slabs. It derives one alpha-informed crown volume per effective masked donor and transforms it through the canonical poses. The cook merges occupied 3D cells into a region-local boundary and joins coplanar faces. Empty cells between disconnected crowns remain open. The output contains positions and indices with an explicit world origin. Each replaced draw ordinal owns all of that draw’s runs in the entire authenticated tier. Opaque trunks continue to use the tier’s ordinary geometry.

The node-packet store writes the footprint, counted mesh and qualification outcome under the existing publication CAS. A change to the canonical plan, effective forest geometry or winning recipe invalidates the outcome. A fresh process can reopen the published outcome and validate the opaque body from the same private store. The bake is independent of the current camera and sun. The authored policy sets the supported minimum world units per shadow texel and the sampled sun elevation range.

The trial uses the recipe at `data/coastal-forest-canopy/settings/forest-canopy.json`. It uses 4.5 m cells and a 3 m optical sample lattice. Ten holdout directions span 3°–68° of sun elevation at shifted azimuths and phases. The comparison rasterizes the effective canonical LOD2 donor positions, masks and cutoffs. It records point-sampled missing and added coverage and compares the amount of shadow over 12 m footprints. A filled gap has at most 12.5% reference coverage and at least 50% proxy coverage. The reported gap fraction uses footprints touched by either raster. These angular projections characterize caster coverage for native receiver tests.

```powershell
$proof = 'artifacts/forest-canopy'
New-Item -ItemType Directory -Path $proof
& target/release/mundus-pack.exe pack data/coastal-forest-canopy "$proof/settings-pack"
$original = 'artifacts/unified-residency/original-coastal-v8/pack'
$expanded = '.worktrees/unified-residency-corpus/local-data/goal-02/expanded-v8/pack'
& target/release/mundus-cook.exe forest-canopy --node 1024 8 4 "$proof/original-cache" $original "$proof/settings-pack"
foreach ($node in @(@(2,4), @(2,5), @(3,4), @(3,5))) {
    & target/release/mundus-cook.exe forest-canopy --node 512 $node[0] $node[1] "$proof/expanded-cache" $expanded "$proof/settings-pack"
}
```

Omitting `--node` cooks the authored startup tiers. The test packs already contain the ordinary forest tier and node-packet policies and the effective `forest-far` geometry. A game run mounts the recipe pack and opens the matching private node-packet cache at `<hlod-cache>/<base-pack namespace>/forest-node-packets`. Use a separate working copy of a measured cache if the game will publish new entries.

| Packed region | Masked poses | LOD2 alpha triangles | Ordinary tier alpha triangles | Opaque proxy triangles | Ordinary total → proxy total | Body bytes |
|---|---:|---:|---:|---:|---:|---:|
| Original 1024 m `[8,4]` | 6,709 | 897,700 | 179,540 | 70,594 | 467,654 → 358,708 | 1,387,356 |
| Expanded 512 m `[2,4]` | 3,272 | 438,640 | 166,256 | 32,956 | 398,552 → 265,252 | 642,552 |
| Expanded 512 m `[2,5]` | 2,291 | 303,680 | 115,720 | 26,024 | 285,082 → 195,386 | 508,896 |
| Expanded 512 m `[3,4]` | 3,083 | 414,800 | 156,952 | 32,468 | 377,026 → 252,542 | 634,260 |
| Expanded 512 m `[3,5]` | 1,367 | 177,380 | 68,284 | 17,062 | 181,378 → 130,156 | 336,336 |

The original tier used 23.30% fewer total triangles and the four expanded tiers together used 32.10% fewer. Worst original missing and added samples were 27.17% and 11.91% of reference coverage. The largest filled-gap fraction was 0.109% and the largest coverage RMSE was 0.198. Across the expanded tiers the respective maxima were 32.20%, 30.34%, 0.491% and 0.202. These costs and measures cover the listed nodes. Native C3 admission, coverage of the complete cascade, masked fragment counts and low-sun receiver quality require separate measurement.

The original debug canopy cook took 4.27 s cold and 33.5 ms warm, including commit and body readback and excluding canonical slab preparation. Expanded per-node times were 892–2,235 ms cold and 10–16 ms warm. Full private stores occupied 2,289,754 B and 3,398,772 B including the canonical products and catalogs. The host logs and packed fixtures are under `.worktrees/coarse-canopy-cook/target/forest-canopy-host/final`.

## Historical packed input proof

The version 1 producer ran against the original Coastal placeholder meshes and textures. Its decoder reopened each output level. An independent payload comparison verified exact nested oriented position, normal and UV triangles and matching conservative AABBs and material receipts. Two cooks emitted identical catalogs and payload bytes. [Packed validation](../../../artifacts/lighting/recovery/coastal-forest-far-lods-native-v1/final-validation.json)

| Asset | LOD2 triangles | LOD3 | LOD4 | LOD5 candidate |
|---|---:|---:|---:|---:|
| Alpine snag crown | 72 | 48 | 32 | 24 |
| Alpine snag trunk | 176 | 116 | 80 | 44 |
| Coast spruce crown | 120 | 72 | 48 | 24 |
| Coast spruce trunk | 174 | 114 | 78 | 42 |
| Highland fir crown | 120 | 72 | 48 | 24 |
| Highland fir trunk | 174 | 138 | 102 | 54 |
| Silver birch, valley oak, woody alder crown, each | 140 | 84 | 52 | 28 |
| Silver birch, valley oak, woody alder trunk, each | 126 | 90 | 66 | 42 |
| **Total** | **1,634** | **1,082** | **742** | **422** |

Total index counts are 4,902, 3,246, 2,226, and 1,266. The derived geometry occupies 189,544 bytes, with a 64,331-byte manifest and 1,981-byte catalog. The cook reads 7,039,184 bytes of packed mesh and crown atlas payloads. The repeated catalog SHA-256 is `66746ab6d0b2b2dd3389be4fef37a35b3c3d1e1f1f80a44bb4ea82f8cc5ae3ac`.

The normalized alpha-cutout probes have mean silhouette IoU of 0.860, 0.726, and 0.571 against LOD2. The worst views reach 0.541, 0.321, and 0.258. Alpine snag uses a third complete card in LOD5, which keeps the strict reduction and raises the earlier two-card minimum from 0.143 to 0.258. These diagnostics use mip-zero alpha and fixed orthographic projections.

For optical acceptance, compare the 4 km Coastal forest scene under the same camera, exposure and lighting, then fly the authored band transitions in both directions. Capture matched silhouette and alpha coverage crops, inspect persistent holes and silhouette pops, and record indexed work and alpha fragment invocations. Include sparse snag and dense conifer and oak cohorts. Use the existing independently selected shadow and reflection paths as controls. Release LOD5 after the actual 1024 m consumer passes that scene and motion check.
