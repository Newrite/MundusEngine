# Directional shadow fragment samples

Set `MUNDUS_SHADOW_MASK_SAMPLES` to an eye, cascade, and comma-separated list of app frames. For example, in PowerShell:

```powershell
$env:MUNDUS_SHADOW_MASK_SAMPLES = 'main:2:280,320,360'
python -B tools/gpu_capture.py --inherit-render-environment "$arm/viewer.log" -- $viewer --pack $pack --config $config --capture-spawn "$arm/capture.png"
```

Use `main` or `mirror` and cascade `2` or `3`. Select frames the capture or existing route actually reaches and allow several later frames for readback. The result is `shadow-mask-fragments.json` beside the capture or in the route evidence directory. Use separate directories for the original and expanded packs and each stock/forest/stock arm. Keep the pack index, binary, pose, sun, eye, cascade settings, raster, and route phase matched between arms. Disable GPU timing and other pass observers for this functional run. Remove the environment variable after collection.

On Vulkan the observer records fragment-shader invocations of certified StandardMaterial mask draws in the selected, actually issued direct shadow pass. Query boundaries follow contiguous runs of physical masked commands. Each query interval belongs to the actual stock or forest proxy draw commands that opened it, including when the roles interleave. Each sample has at most 4,096 query intervals (wgpu’s query-set limit), a 32 KiB readback, and one outstanding mapping. A known static depth seed precedes the measured residual. Unknown physical pipeline classes, untracked access, indirect commands, query saturation, and conflicting observers invalidate totals.

Reduce only samples with `status = mapped`. Compare `masked_fragment_shader_invocations` and `mask_draws` for each matched physical pass. `physical.forest_cut` identifies a grouped forest substitution, and `proxy_mask_draws` counts its masked draws. A sampled pass can also issue independent regional canopies. Their position-only pipeline is fragment-free and contributes to `other_draws`. Use the C3 physical census to identify those independently submitted draws. The two reported fragment subtotals sum to the total. `masked_fragment_invocations_per_raster_texel` divides by the physical raster rectangle area. Unique visible mask coverage requires a separate measurement.

```powershell
(Get-Content -Raw "$arm/shadow-mask-fragments.json" | ConvertFrom-Json).samples |
    Select-Object app_frame, eye, cascade, status, queue_id, submission_id, mask_draws,
        proxy_mask_draws, masked_fragment_shader_invocations,
        forest_proxy_masked_fragment_shader_invocations, masked_fragment_invocations_per_raster_texel
```

For an order comparison enable identical grouped forest configuration in both arms and use a mount stack without an independent regional canopy catalogue. Set `MUNDUS_SHADOW_FOREST_ORDER=suffix` for the production suffix order and `MUNDUS_SHADOW_FOREST_ORDER=anchored` to try recording proxies at their first covered source. This override is installed only for a functional sample run. Retain paired mapped frames with the same nonempty `physical.forest_cut_key`, raster, projection, bias, draw counts, input pack and pose. The key fingerprints accepted cohorts' authored slab identities and row ranges, authored mesh variants and materials, model draw sizes and mask cutoffs, and stock draw/index counts. Check `physical.forest_order` to confirm the arm. Both orders submit the same qualified material cohorts through the regular physical pass.

Queue, submission, texture, and entity IDs are process-local. Verify the queue receipt within each run. Across runs compare role, cascade, projection bits, size, raster, and depth/normal bias together with the input and pose manifest. Report missing, duplicate, unsupported, or incomplete rows explicitly.
