# Conservative skinned coverage

The whole-room GI worker uses the placements from the admitted raster room when that room contains weighted draws. The worker uses the same translation-padded, rotated animation envelope as raster placement preparation. Placement and sun revisions, the raster room root and the main eye govern publication. Extraction rechecks the propagated room root and sun. The immutable placement snapshot is charged against the existing geometry metadata budget. The mounted scene byte limit and the existing restrictions on whole-room terrain, grass and water still apply.

Skinned geometry contributes one unknown box per admitted placement and has no triangles in the GI acceleration structure. The paged worker already derives these boxes from the placement index. A primary or lighting segment crossing an envelope before its relevant hit loses coverage and retains environment diffuse there. Unrelated opaque primitives and single-LOD rigid mesh triangles retain their ordinary transfer. In this whole-room path, meshes with selectable raster LODs and materials with unverified opacity also use their draw bounds. The animated vertices and shadows remain in the ordinary raster pipeline. Skin seeding, time updates and buffers follow existing viewer settings. The envelope gives pose-independent GI coverage and does not model intersections against the deformed mesh.

## Production reading invariant

```powershell
cargo test --locked -p mundus-viewer mounted_skin_bounds_keep_unrelated_triangles_in_loose_and_packed_rooms
```

The test uses the mounted VFS and runtime room preparation, checks a translated and rotated padded skin envelope exactly, and compares the remaining triangle payloads, material table and transforms against the original room. A changed loose record affects a new preparation. Assembly from the previous preparation still uses its own snapshot. A missing actor payload makes any attempted fallback to rest triangles fail, while the geometry metadata and scene byte limits remain enforced.

## Native receiver check

Use the release viewer with DLAA and the exclusive native GPU slot. Point `$Inputs` to the nine cooked arms under `artifacts/lighting/gi-skin/bc5d1fa-inputs` and `$Out` to a fresh directory. The runner requires Python with Pillow for reading the whole-room screenshots.

```powershell
pwsh -File docs/lighting/validation/gi/capture_skin.ps1 -Viewer $Viewer -Inputs $Inputs -OutputDirectory $Out
python -B docs/lighting/validation/gi/compare_skin.py $Inputs $Out
```

The runner pins the executable, DLSS library, scripts, all four configs, authored records, geometry, loose products and the pack indexes and shards. Before each comparison, the reducer independently reconstructs the translation-dependent pad and outward f32 rounding from the frozen actor descriptor and pose. It confirms the recomputed finite-segment prediction against the cooked input receipt. To regenerate the source records and geometry receipt, use `python -B docs/lighting/validation/gi/prepare_skin.py $Branch $Fresh`, where `$Branch` is the verified `converted-branch` directory under `local-data/streamed-skin-corpus-82dde34`. For each of the three source worlds the original input bundle used `mundus-cook --loose`, `mundus-cook` and `mundus-cook --placement-pages`.

- Every arm requires the same current traced, published and raster-bound generation at capture and a stable ABBA geometry and ray receipt. The scoped branch box changes the unknown inventory. Three rigid BLAS products and their certified triangles survive. Crossing additionally requires nonzero region uncertainty and lit rigid rays. Whole-room skin arms require the raster skin reservation receipt.
- Whole-room loose and pack use the median RGB display codes of the centre receiver's 7×7 crop. Normal-minus-muted must add at least two codes per channel in each repeat. Clear and original must agree within two codes. Crossing must retain less than 75% of the clear change. Pack and loose must agree within one code and have the same geometry and ray receipts. These results quantify display RGB for the whole-room path.
- Paged pack uses all eight matched pre-DLAA HDR phases, the exact active probe, deferred G-buffer, outside control and the interpolated atlas lobes from the wall reducer. Its centre radiance must agree with the independent aperture prediction within 25%. Every phase also has to produce a positive HDR change of at least 0.002, one percent of baseline and eight baseline half-float steps.

The frozen preflight predicts the same centre +Z incident light for original and clear. It predicts 125.99 units for the whole-room field and 146.99 for the paged field. Crossing loses ten useful donor rays in each layout and retains 29.98 and 34.97 units respectively. The archived skin-free [wall check](WALL.md) observed 146.875–148.375 incident units and an HDR increase of 0.022217–0.022888 per channel in the paged layout. Its 7×7 display RGB increase was (11, 10, 9) codes in both repeats. `comparison.json` reports the candidate's observations separately from these predictions and archived measurements.
