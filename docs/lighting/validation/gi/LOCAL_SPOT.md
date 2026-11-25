# Finite spotlight irradiance

The optional `ray_irradiance.local_spot_id` selects one existing `local-lights/<space>.json` spotlight by authored ID. With the option absent, the integrator traces the existing sun and no additional segment. The fixture uses exactly the production light record, cooker, renderer and batched deferred receiver. A separate `spot_source_probe` option exercises a live source change and exits after three complete eight-phase captures.

## Source and publication

`mundus_world::LocalLights::read` validates the mounted record. During the ordinary room admission loop, the stream retains the matching spawned entity. The integrator reads its actual `SpotLight`, pose, parent, layers and visibility. Entity generations and all three GPU uniform vectors participate in field ownership. Changing the photometry, transform or room retires the current field through the ordinary generation rejection and rebuild path. Extraction rechecks the selected entity after transform propagation, including changes made after the app's scheduling check. The render-world preparation removes a rejected physical probe before drawing. A hidden or zero-intensity source contributes zero. Missing components on a selected entity, unsupported radius or textured emission, transformed room roots, and uncertain pose/layer ownership withdraw the source-dependent field.

The supported hard spotlight uses the raster position and forward axis, linear RGB times lumens divided by 4π, inverse-square attenuation, smooth range cutoff and the squared inner/outer cosine ramp. See `environment::spotlight`, vendored `bevy_pbr/src/render/light.rs` and `pbr_lighting.wesl`. Each certified front-facing hit can cast one bounded segment from its biased geometric surface to the source. It uses the same TLAS, alpha policy, unknown-region inventory and ownership as the primary query. An unserviced segment has zero coverage and retains environment fallback. Local and sun contributions share the existing Lambertian transfer and signed ambient-cube accumulation.

The selection performs two constant-time ECS lookups per source check. It adds 48 bytes to each trace uniform, 16 bytes to the GPU counter buffer and 16 bytes to its readback. It allocates no additional acceleration structure or texture. Jobs with a selected active spot start conservatively and use their own timestamp feedback. Sun-only full-field calibration cannot admit a spot job. Raw timings include all batches, GPU trace peak, CPU upload time, timed BLAS/TLAS builds and returned result latency. They do not measure whole-frame or whole-process occupancy.

## Independent native gate

Run from this checkout with a freshly built pinned viewer and production cooker. Supply a fresh output directory. The runner fingerprints the executables, DLSS library, source records, packed active indexes, both configs and reduction scripts.

```powershell
pwsh -File docs/lighting/validation/gi/capture_spot.ps1 -Viewer <release-dir>/mundus-viewer.exe -Cook F:/MundusEngine/target/cooked-placement-pages/release/mundus-cook.exe -OutputDirectory <fresh-output>
python -B docs/lighting/validation/gi/compare_spot.py <fresh-output>
```

Each of the three spaces uses the same offscreen white donor and the same two deferred witness pixels. The 5,000,000 lm source points along +X toward the donor, has a 9 m range and a 28°–45° cone. A black opaque plate intercepts the source/donor segment in the blocked control. Rotating the same source away from the donor gives the off-cone control. Both witness pixels receive zero direct spot light. The independent ray-box integration over the trilinear +Z probe lobe predicts additional incident RGB of [117.2021, 61.2406, 25.0861] for the open geometry and zero for both controls.

Four muted/normal ABBA processes per space register the source on, set the ordinary raster component's intensity to zero, and restore its original value on that same entity. Require the preceding generation's withdrawal and fresh GPU receipt at each mutation, eight distinct DLAA phases per stage, same physical view/probe/atlas/texture/deferred material and identical repeated stages. Positive channels must exceed 0.002, one percent of the baseline and eight half-float ULPs, agree with the sampled deferred term, and recover the predicted incident RGB within 25 percent. The blocked, off-cone and outside HDR deltas must be exactly zero. The reducer reports each mutation's first and eighth qualified GPU readback from the native monotonic clock. Check the independent per-job trace budget (the stricter of the configured limit and 650 µs), first-use ≤250 ms and stable ≤1 s flags alongside optical acceptance. Full frame and resident memory still require the integrated ledger.

## Remaining source coverage

The sun is traced through the existing directional visibility path. This addition covers one selected streamed hard spotlight. Other local lights, arbitrary source sets and soft/projected spotlights need independent allocation and cost evidence. The atmosphere/environment probe remains the renderer's sky/IBL fallback. Traced sky needs the authoritative directional sky radiance, its revision and a certified miss/escape path with a defined fallback blend. The authored rigid `BaseObject` currently supplies base RGB, alpha and an optional base-color texture. Traced emissive transfer requires an authored emission quantity and the same admitted raster material ownership. Neither sky nor emissive transfer is part of this witness.
