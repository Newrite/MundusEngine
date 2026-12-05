# Authored spotlight shadow admission

The viewer applies this policy when its JSON config contains `local_spot_shadows`. The game and editor read version 2 `local-lights/<space>.json` through the VFS. Each record supplies `point_lights` and `spot_lights` arrays, which can be empty. IDs are unique within the room across both arrays. A point light supplies `id`, `position`, sRGB `color`, `lumens`, `range_meters`, and `shadows`. Spots also supply `direction`, `inner_angle_degrees`, `outer_angle_degrees`, and `volumetric`. Recook source packs containing the previous local-light record after adding the required point-light array.

Point lights and spots without the managed policy use stock Bevy admission. In paged rooms, a requested local shadow needs the current caster pages within the light's conservative range bounds if those bounds reach a receiver view. Once a map is enabled, a gameplay change to the light's room-local transform and range keeps the old pose until the new caster pages are ready. The pending cut loads alongside the active cut while camera coverage proceeds independently. Spot rotation can reuse pages within unchanged range bounds. Room retirement discards both cuts.

```json
{
  "local_spot_shadows": {
    "active_depth_bytes": 16777216,
    "selection_budget_us": 100,
    "minimum_residency_ms": 150,
    "priority_margin": 0.15
  }
}
```

`active_depth_bytes` funds the nominal texel payload of active spotlight D32 planes. A spot uses the stock directional/spot array side, so one plane costs 16 MiB at 2048 and 64 MiB at 4096. The viewer also reserves the renderer's maximum directional layer count against the device limit. A zero-byte policy gives authored spots their normal unshadowed surface contribution. Author an emitter's shadow intent, color, range and intensity in the world record in all modes.

The viewer evaluates the current active 3D cameras after camera and transform updates. This includes portal and planar reflection render cameras when present. Candidate influence uses the outer cone, finite attenuation range, luminance-weighted intensity, approximate projected footprint and viewport area. The highest influence across the views determines relevance. Exact ties use the authored light ID and the space ID. The selector uses the live room root and light entity generations for ownership. Room retirement immediately invalidates that ownership even during an unfinished sweep. Incomplete sweeps resume from a frozen view sample, and shortlisted candidates must still qualify in the current view before promotion.

The optional ranking budget is measured in elapsed microseconds. One indivisible ranking or publication step can overrun, and its excess reduces later allowance. The viewer accounts mandatory invalidation separately. An eligible incumbent gets the configured score margin and is held for the minimum residency time unless it loses eligibility or capacity. The active main-eye fog donor keeps its slot while it remains eligible for fog. Starting a fog donor still requires that the surface policy admit an eligible volumetric spotlight. GI reads authored shadow intent on the same streamed spotlight and can trace it with hardware ray queries when the raster map has no slot.

Stock Bevy renders the admitted spotlight maps each frame at one shared resolution. Set `fade_ms` to opt into a linear surface visibility transition. A zero or omitted duration keeps binary handoff and uses the stock shader. The outgoing light retains its plane through fade-out. The incoming spot starts at zero visibility and waits until the actual stock shadow pass has written its current texture and slice and the GPU has completed that write. A new physical target resets this gate. An invalid room, unsupported target or capacity cut retires its affected leases immediately. Fog uses its ordinary shadow term and keeps its actual donor pinned; a pending or retiring map cannot start a new donor. An array resize or slice reassignment can intentionally suppress visibility while the current map is pending. Standard forward, deferred and material-extension PBR pipelines apply intermediate weights. A custom lighting pipeline that does not compile the optional PBR shader definition uses binary visibility after readiness.

The active plane allowance covers logical spot demand, while directional and point backing textures, texture-cache overlap, and submitted GPU work have separate memory costs. Enable `receipts` only for diagnosis. Receipts report app selection, current room and view identities, and render-world prepared spot passes and backing texture descriptors by extracted frame. Prepared passes require the existing draw and timing diagnostics to prove actual GPU execution.

## Native controls

Generate authored single-room holds, a portal pair that reuses light IDs in both rooms, and a fog donor scene. Use matching configuration and a fresh output path for each headless Vulkan run.

```powershell
python docs/lighting/validation/local_spot_fixture.py local-data/local-spot-witness
$cook = '.\target\release\mundus-cook.exe'
$viewer = '.\target\release\mundus-viewer.exe'
$out = 'local-data/local-spot-witness'
& $cook "$out/left" "$out/left-pack"
& $cook "$out/right" "$out/right-pack"
& $cook "$out/backwards" "$out/backwards-pack"
& $cook "$out/portal" "$out/portal-pack"
& $cook "$out/fog" "$out/fog-pack"
python -B tools/gpu_capture.py --inherit-render-environment "$out/left-one.log" -- $viewer --pack "$out/left-pack" --config "$out/one-plane.json" --capture-spawn "$out/left-one.png"
if ($LASTEXITCODE -ne 0) { throw "Spot capture failed. Read $out/left-one.log." }
python -B tools/gpu_capture.py --inherit-render-environment "$out/right-one.log" -- $viewer --pack "$out/right-pack" --config "$out/one-plane.json" --capture-spawn "$out/right-one.png"
if ($LASTEXITCODE -ne 0) { throw "Spot capture failed. Read $out/right-one.log." }
python -B tools/gpu_capture.py --inherit-render-environment "$out/backwards-one.log" -- $viewer --pack "$out/backwards-pack" --config "$out/one-plane.json" --capture-spawn "$out/backwards-one.png"
if ($LASTEXITCODE -ne 0) { throw "Spot capture failed. Read $out/backwards-one.log." }
python -B tools/gpu_capture.py --inherit-render-environment "$out/portal-one.log" -- $viewer --pack "$out/portal-pack" --config "$out/one-plane.json" --route "$out/portal-one"
if ($LASTEXITCODE -ne 0) { throw "Spot capture failed. Read $out/portal-one.log." }
python -B tools/gpu_capture.py --inherit-render-environment "$out/one-fog.log" -- $viewer --pack "$out/fog-pack" --config "$out/one-plane-fog.json" --capture-spawn "$out/one-fog.png"
if ($LASTEXITCODE -ne 0) { throw "Spot capture failed. Read $out/one-fog.log." }
```

Compare the left and right fixture with `stock.json`, `zero-plane.json` and `two-planes.json` using the same pack for each corresponding hold. On the backdrop front at Z = −11.9 and Y = 1.7, inspect the blocked center of each cone at X = −4 and +4. The matching X = −5.65 and +5.65 controls are independently lit and X = 0 is outside both cones. With one slot, the center in its admitted cone should retain its blocker; the other center should use unshadowed light. The backwards hold should retire the last shadow request.

The portal route produces native screenshots and a `frames.csv` through the actual room crossing and return. Match receipt view and owner identities before crossing, in the destination, after eviction, and after origin readmission. The two rooms use the same light IDs and positions and distinct emission colors. Compare the room roots and extracted light generations as well as the label of each prepared pass. The fixed holds are separate launches. Use an explicitly interactive windowed viewer session for manual continuous crossings and near-tie reversals.

## Handoff controls

`one-plane-fade.json` uses one charged slot and a 250 ms transition. For this manual scenario, launch the left fixture in an interactive window with this config and leave the viewer running. At the authored pose, wait for west to reach full weight. Strafe to X = +2.8 with yaw fixed and wait for east. Cross back through the near-tie region and reverse briefly before reaching the other hold. Rotate 180° at a fixed position for the negative case. Repeat with `one-plane.json` and compare the same positions and exposure.

The fade receipt lists light entity, desired state, visibility in [0, 255] and completed physical revision in the app frame. Match the render-world prepared pass for the same entity and frame. On an ordinary handoff, weight on the outgoing entity should decrease while it retains the slot. Its successor must start at zero and increase only after receipt of its own write. When there is no eligible view, the selector must retire the slot immediately. The existing portal route remains the automated room-cut and readmission control. Per-frame receiver readback during a continuous move is separate from these selection receipts.

Save the live viewer log and run `python docs/lighting/validation/validate_local_spot_fixture.py --fade-log <log>` to check a complete same-room west-to-east weight sequence, the reported GPU-write readiness, and a later active view with no selected or prepared spot. The camera turn remains an input to this proof.

## Automated HDR, handoff and fog witnesses

Use the packs generated above. The same generator writes the EV100 2 configurations, the three paired HDR points and two camera routes. Run serially on a free Vulkan adapter with a fresh output directory.

```powershell
$capture = (New-Item -ItemType Directory -Path "$out/optical-captures").FullName
$env:WGPU_BACKEND = 'vulkan'
$env:RUST_LOG = 'info,wgpu_core=warn,wgpu_hal=error'
$env:NO_COLOR = '1'
$policies = [ordered]@{stock='stock'; zero='zero-plane'; one='one-plane'; two='two-planes'}
foreach ($side in 'left','right') {
    foreach ($arm in $policies.Keys) {
        $config = $policies[$arm]
        python -B tools/gpu_capture.py --inherit-render-environment "$capture/$side-$arm.log" -- $viewer --pack "$out/$side-pack" --config "$out/optics-$config.json" --capture-spawn "$capture/$side-$arm.png" --capture-spawn-fixture "$out/optical-fixture.json"
        if ($LASTEXITCODE -ne 0) { throw "Capture failed in $side-$arm" }
    }
}
python -B tools/gpu_capture.py --inherit-render-environment "$capture/handoff.log" -- $viewer --pack "$out/left-pack" --config "$out/optics-one-plane-fade.json" --capture-spawn "$capture/handoff.png" --capture-spawn-fixture "$out/handoff-fixture.json"
if ($LASTEXITCODE -ne 0) { throw 'Handoff capture failed' }
python -B tools/gpu_capture.py --inherit-render-environment "$capture/fog.log" -- $viewer --pack "$out/fog-pack" --config "$out/optics-one-plane-fog.json" --capture-spawn "$capture/fog.png" --capture-spawn-fixture "$out/fog-fixture.json" --capture-spawn-wait-sun-fog
if ($LASTEXITCODE -ne 0) { throw 'Fog capture failed' }

$verify = 'docs/lighting/validation/validate_local_spot_fixture.py'
python -B $verify $capture
python -B $verify $capture --optical
python -B $verify --fade-log "$capture/handoff.log" --round-trip
python -B $verify --fog-log "$capture/fog.log"
```

The HDR verifier joins the pre-tonemap pairs and opaque receiver depths to the selected eye and prepared lights. The handoff route crosses both endpoints before turning away from both cones. The fog route repeats the lateral motion and finishes at the backdrop edge outside both cones, where the spot slot must be retired while the native sun fog pass continues. Keep the fog donor, prepared map and native pass receipts from that same run. Use the separate [medium response control](volumetric-fog.md#authored-spotlight) to isolate spotlight in-scattering.
