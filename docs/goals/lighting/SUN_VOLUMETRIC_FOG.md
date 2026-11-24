# Sun volumetric fog

The viewer integrates a homogeneous participating medium on the main HDR perspective view. An eligible authored sun and a budgeted shadowed spotlight can illuminate it separately or together. The march uses the same shadow maps as surface lighting with one hardware 2×2 comparison per covered sample and emitter. The `sun_volumetric_fog` GPU span covers the march and premultiplied composite. Set `lighting.volumetric_fog.resolution` to `full` for the reference, or to `half` or `quarter` for reconstruction. The default is `full` when fog is enabled.

The shader stops at the nearest opaque depth or at its configured world-space ray limit. A valid packed sun further clips the interval to its farthest allocated cascade. A sample outside the shadow projection contributes no sunlight. Fog uses the atmosphere's direct-sun transmittance when present. Fog extinction still attenuates the background in shadow. Distance fog and the atmosphere remain independent effects. The shader has no history or per-step loop over local lights.

## Stable aerial lookup

`atmosphere_stable_aerial_rays` is an opt-in viewer launch setting. It generates the aerial LUT from the unjittered inverse projection of a supported perspective LUT view. The opaque atmosphere application shifts its lookup UV by the difference between the packed jittered and stable projections. It still reconstructs depth and applies atmospheric transmittance on the actual current ray. The mode reports its effective state per view and falls back to the current projection for unsupported inputs. It uses the existing atmosphere view uniforms and adds no persistent texture.

With `atmosphere_lut_reuse` also enabled, submitted stable tables can survive changes in temporal jitter. Camera position, orientation, projection, selected atmosphere transform, optical inputs, light order and radiance, sample settings, texture identity, and queue confirmation remain part of reuse validation. Sky and environment LUTs use their existing angular parameterization. Sky, reflection export, transparency, and participating fog keep their present scheduling. Measure the aerial dispatch and atmosphere application separately before counting a combined budget result.

## Lighting quality editor

The editor's **Lighting quality** panel controls fog on the main camera. **Advanced → Volumetric fog** exposes resolution, step count, integration distance, water prefix, and a budget of zero or one authored shadowed spotlight. Enabling the water prefix from full resolution selects half resolution. Selecting full resolution turns the water prefix off. Each control resets to the selected provisional preset's value. The built-in presets leave volumetric fog off.

**Applied to main camera** shows device support, march extent, active settings, and the separate status of the sun, spotlight, and water prefix. The selected spotlight still needs an allocated shadow slice in the render world. **Save lighting quality** writes the same version 1 VFS profile used by AO and contact shadows. It preserves the requested choices and stores the latest camera-side observation when available. Reopening the profile resolves the requested settings against the current adapter and scene. The medium's coefficients remain in the typed configuration and the authored light remains in the world record.

At 3440×1440 and 12 steps, `full` permits up to 59.44 million march samples. `half` permits up to 14.86 million and adds a full-resolution resolve. Those bounds precede coverage and transmittance cutoffs. The half-resolution pass uses two view-local targets at 1720×720. RGBA16F stores premultiplied in-scattering and transmittance and R32F stores the nearest reverse-Z depth in each 2×2 tile. The pair uses 14,860,800 logical bytes (14.17 MiB) excluding driver rounding. Attachment dimensions round up for odd viewport sizes. The `sun volumetric fog half-resolution targets` log records both extents and logical bytes when the size changes. The renderer's transient texture cache briefly retains replaced extents on resize. The march overwrites both attachments before every resolve, and the mode retains no history across cuts.

`quarter` marches an 860×360 grid at the same output resolution. It permits up to 3.72 million march samples at 12 steps. It takes the nearest reverse-Z depth across each 4×4 tile and uses the same full-resolution resolve. The medium and depth targets use 3,715,200 logical bytes, or 6,192,000 with the water prefix. Mapped diagnostics report `sun_fog_march_quarter` and `sun_fog_resolve_quarter` inside the unchanged fog envelope. The larger tile can extend the conservative shortening of background rays near a small occluder. Measure the width of that region at thin opaque and water silhouettes before accepting the mode. There are no accumulated samples across frames.

The resolve reads the full-resolution opaque depth and bilinearly combines neighboring tiles within a 5% reverse-depth ratio on the near side. Sky uses sky taps. If a pixel has no compatible neighbor, its home tile provides the conservative near bound. This can underscatter adjacent background pixels around thin foreground silhouettes. Compare both sides of each depth discontinuity during movement. The two attachments require support for sampleable RGBA16F and R32F render targets and at least two color attachments.

The reference render pass runs after the main transparent pass and atmospheric sky, before early post-processing. Its march uses opaque depth behind alpha-blended water. The portal render-to-texture view receives no participating medium. The main view marches up to the opaque aperture when visible. The C3 rigid-caster footprint uses the whole guarded view slice projected along the light direction. The ray samples share that slice and use the same shadow depth bias and smaller 2×2 footprint.

Sébastien Hillaire's Frostbite SIGGRAPH 2015 slides 27–30 derive the analytic integration of in-scattered light over transmittance and describe separate treatment of transparent surfaces. This implementation uses that segment integral with midpoint samples of the current CSM. It allocates no froxel grid and performs no temporal reprojection. Test for light leaks and step banding against a high-step reference. [Author's course deck](https://www.slideshare.net/slideshow/physically-based-and-unified-volumetric-rendering-in-frostbite/51840934).

## Locked shadow witness

Build a release viewer from this revision. The fixture's fixed camera points down −Z at a uniform backdrop. The authored roof occupies x = −6.5 to −3.5 m, y = 3.0 to 3.2 m, and z = −9 to −3 m. Light travels along (1, −0.5, 0). Both test rays reach the same grey backdrop at the same distance. Inspect 21×21 pixel patches centered at (1280, 720) and (2160, 720) at 3440×1440. A CPU ray-box check with 32 midpoints intersects the roof's shadow at 16 samples for every left-patch pixel and at zero samples for every right-patch pixel.

From the repository root, use a fresh output directory. Keep the viewer and exposure fixed. Each fog-on mode has a paired arm that removes only the roof placement through a loose VFS overlay.

```powershell
$viewer = (Resolve-Path ./target/release/mundus-viewer.exe).Path
$fixture = 'data/volumetric-fog-lab'
$out = 'local-data/volumetric-fog-witness'
$world = 'world/volumetric-fog-lab/spaces'
$null = New-Item -ItemType Directory -Path "$out/unblocked/$world"
$settings = @{
    exterior_atmosphere = @{ exposure_ev100 = 13.0 }
    lighting = @{ volumetric_fog = @{
        enabled = $false; steps = 32; distance_meters = 20
        extinction_per_meter = 0.075; scattering_albedo = 0.85; anisotropy = 0.0
    } }
}
$settings | ConvertTo-Json -Depth 8 | Set-Content "$out/off.json"
$settings.lighting.volumetric_fog.enabled = $true
$scene = Get-Content "$fixture/$world/witness.json" -Raw | ConvertFrom-Json
$scene.placements = @($scene.placements | Where-Object id -ne 'roof')
$scene | ConvertTo-Json -Depth 12 | Set-Content "$out/unblocked/$world/witness.json"
$env:WGPU_BACKEND = 'vulkan'
& $viewer --loose $fixture --config "$out/off.json" --resolution 3440x1440 --capture-spawn "$out/off.png"
foreach ($resolution in @('full', 'half')) {
    $settings.lighting.volumetric_fog.resolution = $resolution
    $settings | ConvertTo-Json -Depth 8 | Set-Content "$out/$resolution.json"
    & $viewer --loose $fixture --config "$out/$resolution.json" --resolution 3440x1440 --capture-spawn "$out/$resolution.png" --capture-spawn-wait-sun-fog
    & $viewer --loose $fixture --loose "$out/unblocked" --config "$out/$resolution.json" --resolution 3440x1440 --capture-spawn "$out/$resolution-unblocked.png" --capture-spawn-wait-sun-fog
}
```

Compare the patch medians on the same exposure. With fog on, the left patch should receive visibly less in-scattering than the right. Removing the roof should restore left-patch in-scattering while leaving the right patch near its previous value. Check the fog-off baseline for any remaining surface difference. Treat the PNG as a visual witness and use linear HDR for quantitative luminance. The fog wait requires encoder GPU timestamps and a completed `sun_volumetric_fog` diagnostic. Its log confirms a warmed submission before the capture.

## Coastal Continental and GPU cost

Copy `config/viewer-coastal-continental.json` for three arms with identical output resolution, exposure, terrain budgets, cascades, resident content and AA. Enable `profiling.gpu_frame_timing` and `profiling.gpu_pass_rows` in all three. Vary only fog mode (off, full, half). Start with 12 steps, 180 m, extinction 0.003/m, scattering albedo 0.8 and anisotropy 0.35. Use one warmed native Vulkan binary and run `--terrain-flight-route <fresh-dir> --flight-profile valley-still`, then `sea-still`, `snap-turn`, and the existing flight across the valley. Inspect the effective fog settings log and select mapped, valid `sun_volumetric_fog` spans in `gpu_pass_rows.csv` by flight row. The half arm also has nested `sun_fog_march_half` and `sun_fog_resolve_half` pass spans on devices with inside-pass timestamps. Count their enclosing span once. Keep atmosphere LUT, sky, aerial perspective and environment-map spans separate, and report the combined volumetrics row once. Report missing samples separately.

Use the existing Coastal 5° sun and fixed camera overlays from `artifacts/coastal-highlands/shadow-mask-cost/low-sun-fixed/prepared.json` for ridge and forest tests. To reach the 1640 m mountain and 1805 m forest receivers, use the same diagnostic 2000 m range and 0.00035/m extinction in both fog arms, and raise the reference arm to 64 steps for boundary and banding checks. Check CSM transition seams, terrain horizon disagreement, inadequate caster residency, leaking at the coastline, tiny foliage silhouette loss, abrupt camera turns and portal crossing. The terrain receiver additionally uses the terrain horizon where available. This first fog pass uses CSM visibility and needs a separate horizon-coverage check in the dual-shadow mode.

Native timing and visual acceptance are pending. Compare thin blockers, depth discontinuities, cascade edges, the paired shadow witness, cuts and resize before enabling a default preset. Include reconstruction and composition in the 0.40 ms combined GPU budget.

The sun march keeps its current cascade between successive midpoints. Compare this change with parent `1004625` at the same mode, range and step count. The sampled cascade and the strict far boundary should agree for every midpoint, including exact split boundaries. Compare `sun_fog_march_half` and the enclosing `sun_volumetric_fog` span. The timing benefit needs native measurement.

## Transparent water

Set `lighting.volumetric_fog.transparent_water` to `true` with `half` or `quarter` resolution. The mode selects one elevation from the authored water geometry in the main space. It requires coplanar water and a view without other alpha-blended standard materials. A room with sloped or multiple-height water continues to use the reference ordering. The effective fog log reports the selected elevation as `water_plane_height`.

The march writes the opaque integral and the prefix to the analytic plane hit in the same loop. A partial step uses that segment's sampled visibility and Beer transmittance. The opaque result composites after standalone sky and current-frame opaque reflection export, before transparent blending. Water reads its prefix from the current view and evaluates `S_water + T_water * C_water` before its usual alpha blend. The background already carries its own fog. Each water fragment reads one tile from the shared march. The portal and reflected views have independent render targets.

At 3440×1440 the additional 1720×720 RGBA16F prefix uses 9,907,200 logical bytes. The three attachments total 24,768,000 bytes (23.62 MiB). Each water fragment loads its containing tile. A tile whose nearest opaque hit is in front of the water plane has no water prefix. This can leave under-fogged water at thin shoreline silhouettes. The prefix and opaque target are regenerated each frame. Pending pipelines clear the prefix before transparent rendering so it cannot retain a previous room or extent.

Use a fresh overlay on the locked shadow witness. Remove the backdrop, add an authored horizontal rectangle from x = −12 to 12 m and z = −11 to −2 m at y = 1.0 m, and keep the camera and roof. Use vertex indices `[[0,2,1],[0,3,2]]` for the four vertices in that rectangle's X/Z winding `[[-12,-11],[12,-11],[12,-2],[-12,-2]]`. Use opacity 1 and then 0.5, zero flow, scale 32 m, and a neutral water color. Keep range 20 m and 32 steps. With that camera at 3440×1440, the pixels at (1280, 935) and (2160, 935) hit water 5.87 m away. Capture fog off, half with the reference ordering, and half with transparent water enabled. Repeat the three arms with the roof removed. Check opaque shadow behavior above the water, below-water sky through the low-opacity arm, shoreline intersections, two intersecting transparent surfaces, resize, and a portal crossing. Inspect horizontal symmetry with and without the roof and compare at equal exposure in linear HDR. The expected blend is `alpha * (S_water + T_water * C_water) + (1 - alpha) * (S_background + T_background * C_background)`.

Measure the opaque before-transparent GPU span and the paired main transparent pass. The former includes water prefix production and the latter includes the added water sample. Keep the original reflection snapshot, sky, and environment scopes in the ledger. Native quality and timing of this water arm remain pending.

## Authored spotlight

An optional version 2 record at `local-lights/<space>.json` holds a space's point lights and spotlights. The same record is validated and staged by both cooked and loose worlds. The room owns the light entities and their render layer. A spot supplies its position, direction, sRGB color, lumens, range in meters, inner and outer cone angles in degrees, shadow flag and volumetric eligibility. `data/volumetric-spot-lab` supplies a complete example. The world index remains version 8.

`lighting.volumetric_fog.local_light_budget` defaults to 0. Set it to 1 to admit at most one shadowed, explicitly volumetric spotlight in the active view. Admission checks the main-view frustum, the configured fog range and the authored room layer. It ranks candidates by estimated luminance at the eye and breaks ties by authored ID. Room records can contain additional spotlights. The selected spotlight can illuminate fog in a room with no authored sun. Surface lighting uses the original Bevy spotlight and existing shadow-map allocation.

The fog renderer resolves the selected entity to the current frame's packed light index after light preparation. Each sample evaluates the emitter's range and cone, reconstructed spot projection, actual near plane, and hardware 2×2 shadow visibility. It adds that light to the same Beer segment used for solar scattering and the water prefix. With no usable packed emitter, the medium returns zero in-scattering and unit transmittance. If the spotlight has usable visibility and the sun does not, the ray uses opaque depth or the configured distance. The GPU program compiles out the extra sample when no local light was selected. There is no per-step clustered light scan or extra shadow pass.

Run the existing warm spawn capture with `--loose data/volumetric-spot-lab`, `--resolution 3440x1440`, EV100 8, and the medium settings from the roof witness. Keep the authored spotlight's surface lighting and shadows in the budget-0 and budget-1 arms. A CPU cone and ray-box check on the two 21×21 patches at (1280, 720) and (2160, 720) found 18–19 blocked in-cone samples in every left ray and zero in every right ray. A loose copy of the scene with the overhead roof removed should restore left-side volume scattering in the budget-1 arm. A loose copy of the local-light record with `"volumetric":false` should remove the volume term without changing the spotlight's surface contribution. Compare linear HDR in full and half modes. The settings log names the admitted light. Include the local shadow allocation and draws from the existing Bevy diagnostics and compare the fog span before and after admission.

Repeat those captures on a loose scene with `sun` set to `null`. Budget 0 reports `MissingSun`. Budget 1 with an ineligible spotlight reports `NoEligibleLight`. Both should match explicitly disabled fog. Budget 1 with an eligible spotlight reports `sun: None` in the active medium and admits the authored light. The paired budget differences before and after roof removal isolate the local shadow's effect from the surface lighting changes. The local-only native comparison and timings remain pending.
