# Native local shadow motion witness

The fixture mounts one red point light and one blue spot light from an ordinary V2 local-light record. An authored wall receives both lights. A separate authored blocker for each light sits outside the eye frustum. The route adds one bounded moving mesh to the live room and uses the renderer's normal caster path for all three blockers.

Each light starts stationary. The route rotates it, restores it, translates it through a midpoint, restores it again, and reduces its range at the original pose. Separate stages move the caster into each light's receiver ray with the lights held still. Point rotation is the negative control for its axis-aligned cubemap. Spot rotation changes the cone. The unaffected light's matrices, the held camera and exposure, and an unchanged lit wall patch during each caster move supply controls.

Generate a fresh fixture and cook the packed game from that source. Use a current release viewer and Vulkan or DX12 for GPU timestamps. The example selects Vulkan. Run the game and editor separately in GPU headless mode.

```powershell
$fixture = 'local-data/local-shadow-motion'
$viewer = 'target/release/mundus-viewer.exe'
$cooker = 'target/release/mundus-cook.exe'
python docs/lighting/validation/local_shadow_motion_fixture.py $fixture
& $cooker --placement-pages "$fixture/authoring" "$fixture/pack"
$env:WGPU_BACKEND = 'vulkan'
$env:RUST_LOG = 'info,wgpu_core=warn,wgpu_hal=error'
$capture = 'docs/lighting/validation/capture_local_shadow_motion.py'
$options = @('--config', "$fixture/viewer.json", '--local-shadow-motion-fixture', "$fixture/motion.json")
python $capture "$fixture/game.log" $viewer --pack "$fixture/pack" --hlod-cache "$fixture/game-cache" @options --local-shadow-motion-route "$fixture/game"
python docs/lighting/validation/validate_local_shadow_motion.py "$fixture/motion.json" "$fixture/game/local-shadow-motion.json" "$fixture/game.log" game
python $capture "$fixture/editor.log" $viewer --loose "$fixture/authoring" --editor "$fixture/user" @options --local-shadow-motion-route "$fixture/editor"
python docs/lighting/validation/validate_local_shadow_motion.py "$fixture/motion.json" "$fixture/editor/local-shadow-motion.json" "$fixture/editor.log" editor
```

Use fresh log, route output and editor-layer paths. The capture helper writes the native output bytes directly, preserving complete `viewport_hdr` records for the validator. The route writes its observed light poses, caster location, matched receiver depth, queue submission, prepared phase membership and timestamp intervals into `local-shadow-motion.json`. The validator joins each viewport HDR pair by exact request and submitted frame. The same graph submit samples the center of each bound local depth layer and 3×3 neighborhoods at projected receiver and control rays. The verifier checks the physical texture and layer, recomputes receiver projections, and checks the reverse-Z separation between nearer casters and lit controls. The optical verifier uses each pixel's green channel as its neutral baseline for the pure red and blue emitters, and retains all raw scene-linear RGB values.

Every raster action needs a mapped pair of positive endpoints. A short pass may have equal nonzero endpoints at the timer's observed resolution. The route records those pairs separately as `subresolution` and requires the mapped depth witness from the same submit. The verifier excludes those pairs from duration sums and counts them separately. A missing, zero or reversed endpoint cannot certify a raster. Retained layers must have no new raster pair. A timed-out route preserves its latest rejected submission receipt.

Repeat the packed game command with `$env:WGPU_BACKEND = 'dx12'` and fresh capture paths for the DX12 comparison. Keep `WGPU_VALIDATION_INDIRECT_CALL=1` when verifying indirect shadow draws.

The fixed-camera fixture samples 20 holds, including a midpoint for each translation. Its scope is prepared caster membership, GPU pass completion and visible receiver response in this small room.

## Grouped rigid casters

Generate a second fixture with the same motion and optical controls. Pass `--grouped-cooker` when running the generator, then cook and run both modes using the commands above with the second fixture root.

```powershell
$fixture = 'local-data/local-shadow-motion-grouped'
python docs/lighting/validation/local_shadow_motion_fixture.py $fixture --grouped-cooker $cooker
& $cooker --placement-pages "$fixture/authoring" "$fixture/pack"
```

The two static blockers now belong to separate opaque rigid groups. Each group has the original optical blocker and a second member above the measured rays. Normal static batching supplies their `NoAutoAabb` bounds and two model rows. The source mesh has authored levels of 192, 48 and 12 triangles with the same box silhouette. The runtime mover remains an ordinary mesh entity.

The grouped verifier matches both authored transforms to one exact group, checks its current prepared backing and requires one recorded direct draw for that group in each stationary receiver's shared shadow view. It correlates the draw with the completed GPU pass for the same view and frame. Its summary includes the adapter preprocessing mode, source index count, submitted index count and instance count. The primitive witness still uses the original generator invocation.

## Independent compact tiers

Generate a third fixture and run the same game and editor commands with this root and fresh caches.

```powershell
$fixture = 'local-data/local-shadow-motion-compact'
python docs/lighting/validation/local_shadow_motion_fixture.py $fixture --grouped-cooker $cooker --compact-tier
& $cooker --placement-pages "$fixture/authoring" "$fixture/pack"
```

The box silhouette and receiver positions match the grouped fixture. All three meshes cover the same surface. The authored error bounds allow the stationary point face to use compact LOD1 with 144 submitted indices and require the stationary spot slice to use compact LOD0 with 576. Both grouped source draws use LOD2 with 36 indices. Each stationary hold waits for a direct draw with the exact physical view, source handle, two model rows, compact tier and index count. That frame must have no confirmed ordinary or standby full mesh at the requested compact tier. The route and verifier continue to require the original GPU pass, rotation, translation, range, dynamic caster and optical controls.

## Automatically generated opaque tier

The generated-tier variant keeps the same light motion, receiver patches, companion instances and moving caster. The grouped mesh is a flat 13 × 13 grid with 288 triangles in its single authored tier. A fresh packed cook writes the V2 shadow product and its generated index count and certified surface error. Use a current viewer and cooker, fresh caches and separate game and editor route directories.

```powershell
$fixture = 'local-data/local-shadow-motion-generated'
python docs/lighting/validation/local_shadow_motion_fixture.py $fixture --grouped-cooker $cooker --generated-tier
& $cooker --placement-pages "$fixture/authoring" "$fixture/pack" *> "$fixture/cook.log"
$options = @('--config', "$fixture/viewer.json", '--local-shadow-motion-fixture', "$fixture/motion.json")
$capture = 'docs/lighting/validation/capture_local_shadow_motion.py'
python $capture "$fixture/game.log" $viewer --pack "$fixture/pack" --hlod-cache "$fixture/game-cache" @options --local-shadow-motion-route "$fixture/game"
python docs/lighting/validation/validate_local_shadow_motion.py "$fixture/motion.json" "$fixture/game/local-shadow-motion.json" "$fixture/game.log" game --generated-cook-log "$fixture/cook.log"
python $capture "$fixture/editor.log" $viewer --loose "$fixture/authoring" --editor "$fixture/user" @options --local-shadow-motion-route "$fixture/editor"
python docs/lighting/validation/validate_local_shadow_motion.py "$fixture/motion.json" "$fixture/editor/local-shadow-motion.json" "$fixture/editor.log" editor --generated-cook-log "$fixture/cook.log"
```

The stationary point receiver requires a submitted generated draw. The stationary spot receiver requires an exact draw in the tight spot slice and a generated draw from the same group and mesh handle in the farther point face of that frame. The verifier compares both physical projection limits with the cooked error, requires the exact generated index count and confirms the six point faces and spot slice reached the GPU. The original 20 optical samples still verify off-screen static casters, independent light motion, range, the moving caster, and unchanged control patches.

## Completed static local layers

Generate a new grouped fixture with `--grouped-cooker $cooker --retained-layer`, then use the game, editor and verifier commands above with its directory. This arm adds two closed opaque blockers behind the point light. Both occupy one model group outside the eye and spot receiver views. The first point sample requests a fresh write to the rear face, verifies its two-instance physical draw, and records the stock texture, array layer, model group and frame. Subsequent samples require nonempty reuse of that same physical face. The two stationary receiver samples continue to request fresh grouped draws for the original geometry witnesses.

Each of the seven prepared views now reports its stock layer action. Raster requires one valid individual GPU interval. Retained requires a completed earlier producer and zero submitted local intervals or group draws for that view. The verifier also checks the physical content incarnation across observations, rejects retained views containing the ordinary moving actor, and reports the sampled local GPU time and count by action. The optical controls apply to both actions.

## Mixed static seed crossover

Generate two workloads with a current cooker. The lower and dense presets place 8 and 56 closed irregular rock meshes in each of four deterministic spatial bands near and far from the point and spot projections. The bands stay above the sampled optical rays. Within each workload, the OFF and ON arms use the same authoring root, pack, camera, lights, receiver pairs and moving caster. Their viewer configs differ by `exterior_shadows.mixed_local_seed`.

```powershell
$fixtures = 'local-data/mixed-local-shadows'
foreach ($count in @(8, 56)) {
    $fixture = "$fixtures/bands-$count"
    python -B docs/lighting/validation/mixed_local_shadow_fixture.py $fixture --cooker $cooker --instances-per-band $count
    & $cooker --placement-pages "$fixture/authoring" "$fixture/pack"
}
```

Run OFF and ON serially from the same pinned viewer. For each mode use fresh output, HLOD cache and editor-layer directories. The native runner writes its usual `receipt.json` and `native.log` beside `route/local-shadow-motion.json`. Launch each arm with `--headless` and `--config $fixture/viewer-off.json` or `--config $fixture/viewer-on.json`, `--local-shadow-motion-fixture $fixture/motion.json`, and its own `--local-shadow-motion-route $arm/route`. Use `--pack $fixture/pack` in game or `--loose $fixture/authoring` with a fresh `--editor $arm/user` in editor. Pass the two arm directories in OFF, ON order to the verifier.

```powershell
python -B docs/lighting/validation/validate_mixed_local_shadow.py $fixture $off $on game
python -B docs/lighting/validation/validate_mixed_local_shadow.py $fixture $offEditor $onEditor editor
```

The original 20 optical samples still cover moving lights, range changes and off-screen casters. Four extra samples per light measure a cold seed build and three reuses as the ordinary caster clears, blocks and clears the same receiver. The verifier requires the same seed across those three warm holds, zero issued static triangles on reuse, preserved residual draws, and matched receiver and control HDR. It reports stock raster time, cold static build time and restore plus residual time separately. The crossover estimate uses the median paired warm saving and the measured cold surcharge for each physical face or slice. Seed bytes are the distinct immutable D32 backing observed on sampled frames. Compare crossover across workloads on the same adapter.
