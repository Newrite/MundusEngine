# Sun volumetric fog

The viewer integrates a homogeneous participating medium on the main HDR perspective view. The medium uses the active space's authored sun and the same per-view cascade textures and matrices as surface lighting, with one hardware 2×2 comparison per covered sample. The `sun_volumetric_fog` GPU span covers the march and premultiplied composite. Select `lighting.volumetric_fog.resolution` as `full` for the reference or `half` for reconstruction. The default is `full` when fog is enabled.

The shader stops at the nearest opaque depth or at its configured world-space ray limit, and clips the interval to the farthest allocated sun cascade. A sample outside the shadow projection contributes no sunlight. Fog uses the atmosphere's direct-sun transmittance when present. Fog extinction still attenuates the background in shadow. Distance fog and the atmosphere remain independent effects. The shader has no history or local-light loop.

At 3440×1440 and 12 steps, `full` permits up to 59.44 million march samples. `half` permits up to 14.86 million and adds a full-resolution resolve. Those bounds precede coverage and transmittance cutoffs. The half-resolution pass uses two view-local targets at 1720×720. RGBA16F stores premultiplied in-scattering and transmittance and R32F stores the nearest reverse-Z depth in each 2×2 tile. The pair uses 14,860,800 logical bytes (14.17 MiB) excluding driver rounding. Attachment dimensions round up for odd viewport sizes. The `sun volumetric fog half-resolution targets` log records both extents and logical bytes when the size changes. The renderer's transient texture cache briefly retains replaced extents on resize. The march overwrites both attachments before every resolve, and the mode retains no history across cuts.

The resolve reads the full-resolution opaque depth and bilinearly combines neighboring tiles within a 5% reverse-depth ratio on the near side. Sky uses sky taps. If a pixel has no compatible neighbor, its home tile provides the conservative near bound. This can underscatter adjacent background pixels around thin foreground silhouettes. Compare both sides of each depth discontinuity during movement. The two attachments require support for sampleable RGBA16F and R32F render targets and at least two color attachments.

The render pass runs after the main transparent pass and atmospheric sky, before early post-processing. The existing main view water is alpha-blended and has no depth write, so over water the march stops at the opaque depth behind it. Water can therefore receive too much foreground fog. Correct transparent integration requires transmittance and scattering at the transparent fragment's own depth. The portal render-to-texture view receives no participating medium. The main view marches up to the opaque aperture when visible. The C3 rigid-caster footprint uses the whole guarded view slice projected along the light direction. The ray samples share that slice and use the same shadow depth bias and smaller 2×2 footprint.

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
