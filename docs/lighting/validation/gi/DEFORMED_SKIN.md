# Current deformed triangles for RTGI

## Ownership and admission

`ray_irradiance.deformed_skin` selects one untextured opaque actor in a mounted whole room with an immutable packed VFS. The settings name the space and placement and supply `settle_ms` and `max_triangles`. Each exact result owns the room generation, draw entity and selected mesh/material handles along with the current pose generation. Active movement, loose mounts and other unsupported sources use the existing animation envelope. The lease must serve the actual raster draw through the entire asynchronous build, trace and sampling window.

The pinned Bevy skin extractor stages `joint GlobalTransform × inverse bind` matrices in `SkinUniforms.current_staging_buffer`. `prepare_skins` sends that array directly to the GPU. Read only the selected entity's registered rows after `extract_skins`. Compare the complete rows bitwise, including translation. A missing row, detached/replaced draw, unsupported material or a changed palette revokes the old generation during the same extraction. The existing atlas suppression must exclude the old binding before that frame samples it. A current-room check in the next main update drives conservative rebuilding while the actor moves. The complete previous exact field must be treated as obsolete, even where individual probe samples happen to agree.

`MeshStream` and the worker use the same mounted VFS catalog and the existing `MeshAsset` decoder. The lease checks the selected LOD0 raster handle and revokes eligibility on asset mutation or replacement. The worker rereads only its bounded range for one stable asynchronous job. Raster keeps its existing allocation policy. Expanded world-space positions and geometric face normals go into the existing RTGI `Geometry` and `Builder` path under its normal budget. The BLAS cache key includes the exact pose generation. The TLAS matrix is identity because the raster joint matrices already include placement. Every deformed vertex must be finite and inside its established world-space animation envelope. An invalid or unbudgeted product restores the existing unknown-box path.

Keep the current volume and AS contracts. At most one actor BLAS and one ordinary RTGI job per admitted generation share the existing CPU slice and GPU trace scheduler. Unchanged generations do zero new uploads or builds. Accounting must distinguish retained host attributes, worker captures, vertices copied for BLAS input, timed BLAS/TLAS, GI batches and atlas publication. The existing CPU slice is not a GPU execution time guarantee. Record measured device timings and late cancellations. For a transition from held to moving, record the first moved palette, rejection, physical sampling exclusion, and first usable conservative field. Short-lived loss of exact illumination is preferable to using obsolete triangles. A continuously moving actor needs a separate current-pose visibility/update lane and independent GI history policy.

Flax's `AnimatedModel.cpp` and `SkinnedMesh.cpp` at `533d9332f34a98f1e858203cfca390ac94538c45` show that raster draws carry offsets into one shared current/previous palette allocation. This supports consuming the renderer's existing current rows. It does not establish a deformed acceleration structure for Mundus. Verify this invariant against pinned Bevy `extract_skins`, `prepare_skins` and `skinning.wesl`.

## Independent native control

Start with the cooked inputs described in [the conservative fixture](SKIN.md). The generator reuses the verified five-joint `wind-bent-branch` payload, moves `animated-branch` to `(20.25, 4, 8.5)` and sets its base color to black to isolate opaque blocking. The fixed camera and centre receiver stay at the original coordinates. The optional `proof` uses the existing `SkinClock` and waits for the requested physical generation before the ordinary screenshot.

```powershell
python -B docs/lighting/validation/gi/prepare_deformed_skin.py $Inputs $Out --oracle-dir "$DataRoot/artifacts/streamed-skin-native"
& $Cook "$Out/source" "$Out/pack"
$env:WGPU_BACKEND = 'vulkan'
$env:RUST_LOG = 'info,wgpu_core=warn,wgpu_hal=error'
foreach ($variant in @('pose-0', 'pose-05', 'box-05', 'motion')) {
    foreach ($arm in @('muted-1', 'normal-1', 'normal-2', 'muted-2')) {
        $stage = $arm.Split('-')[0]
        & $Viewer --pack "$Out/pack" --config "$Out/$variant-$stage.json" --capture-spawn "$Out/$variant-$arm.png" --capture-spawn-wait-ray-volume *> "$Out/$variant-$arm.log"
        if ($LASTEXITCODE -ne 0) { throw "Capture failed in $variant/$arm" }
    }
}
python -B docs/lighting/validation/gi/compare_deformed_skin.py $Out | Tee-Object -FilePath "$Out/comparison.json"
```

The original wall donor predicts about 125.99 centre +Z incident units for the whole-room lattice. Independent skinning from the original rig, inverse binds and weighted payload predicts an opaque triangle loss of approximately 19.63 incident units for rest and held 0.0 s, and zero loss at 0.5 s. The conservative box intersects more paths and supplies a separate darker control. Validate these analytic rays using their original Fibonacci ordinals, actual intersections and clear subsequent sunlight segment. Require the held 0.5 s run to recover light above both its rest and conservative controls in a matched raster receiver read. Also require one additional posed BLAS with 160 faces, four existing rigid instances retained and zero remaining unknown boxes for this sole actor. A raster-only shadow or screenshot change cannot establish a deformed RT hit. Match muted and normal probe arms or record the actual active atlas lobe alongside the sampled HDR interaction.

The `motion` capture holds 0.5 s until the exact field reaches its physical raster binding, removes the clock override, and waits for a bound conservative generation. The render witness saves the last sampler-visible exact eye, probe, atlas, texture and view before the camera runs. That witness expires on rejection or disappearance of the publication. The PrepareMeshes stage suppresses surviving references to the old allocation before light-probe upload. Before the camera runs, the same render frame checks the old physical image and its aliases against the active probe table. Earlier suppression by the shared albedo gate is a valid way to arrive at zero active old references. The reducer requires the same identities and frame IDs in `skin_pose_raster_bound`, `skin_pose_withdraw` and `skin_pose_raster_drop`, followed by a new box-only `skin_pose_proof_motion` generation. A late completion must remain rejected. Material replacement and room re-entry have their own lease revocation paths.

The two native held repeats on `9dbeb4a` produced centre display RGB deltas `[8,8,7]` at 0.0 s and `[10,9,8]` at 0.5 s. The box control was `[0,0,0]` in both repeats. Both held poses used 160 deformed triangles and a 5-joint raster palette. All four motion processes switched from exact generation 2 to box-only generation 3. Their build lacked the pre-camera retirement witness above. The reducer rejected the motion evidence and the held results remain separately measurable.
