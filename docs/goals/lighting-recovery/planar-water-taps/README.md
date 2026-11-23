# Coastal water's current planar taps

This verification branch records one full-resolution frame of the authored planar water using the prepared stock draw, current reciprocal export binding and primary D32. The opt-in pipeline differs only in fragment output. It runs the same wave derivatives, material input, gloss, SSR and planar sampling branches. Two private integer attachments collect the surviving fragments without atomics in the fragment shader. A subsequent compute pass compacts the pixels into a capped 65,536-record buffer. The receipt requires equality with the native occlusion sample count to reject overdraw, overflow and missing pixel writes.

Use the existing three Coastal mounts, hybrid config, 3440 × 1440 DLAA and frozen viewer/DLL. Leave the stock authored-LOD policy off for intact producer evidence. Set `MUNDUS_PLANAR_WATER_VISIBILITY=238` and `MUNDUS_PLANAR_WATER_TAPS` to a fresh absolute path ending in `.bin`, then run the pinned `measure-standing.ps1` with `-Profile valley-still -Pitch -4 -Altitude 250`. Keep the paired JSON receipt and raw logs. For the authored near-shore spawn, set `MUNDUS_PLANAR_WATER_VISIBILITY=0` and `MUNDUS_PLANAR_WATER_TAPS_ROI=1592,504,256,256` with the capture-valid hybrid config. The ROI preserves the full native viewport, uses scissoring and covers the predeclared shoreline witness around pixel [1720, 632]. The near-shore full view has previously exceeded the sparse capacity. The ROI receipt covers only that rectangle. Diagnostics add replay and readback, so run timing without these variables.

Run `python reduce.py PATH.bin --visibility-log viewer.stderr.log`. The probe records original-shader full-view D32 and forced clear controls in the same frame. An ROI adds two corresponding stock queries scoped to the same rectangle. The reducer requires identical frame, reciprocal camera IDs, link generation, physical D32, native extent, direct draw digest and stock/diagnostic D32 counts. Zero records qualify scoped absence only when the matching stock D32 count is zero and its forced clear control is positive. A missing receipt or no queued draw is unqualified. For west additionally join the app frame to raw GPU rows and its earlier mirror export in the correct graphics submission. The 16-byte header is the little-endian u32 record count, u64 raster query count, and a reserved u32. Each 48-byte record is three groups of four little-endian u32 values:

- Primary pixel xy followed by two reserved words.
- First and second packed atlas xy, exact f32 SSR confidence bits, and stage flags. Coordinates use low 16 bits for x and high 16 bits for y. All bits set means there is no in-range address.
- The two actual loaded half-float RGBA texels, as two u32 words each. If the second projection had no legal load, the final two words instead preserve projected UV as f32 bits when w is nonzero. The stage flags distinguish those cases.

| Flag | Meaning |
| ---: | --- |
| 1 | depth-passing recorded fragment |
| 2 | gloss and facing gates passed |
| 4 | SSR evaluated |
| 8 | SSR fully consumed the reflection |
| 16 | attempted first planar lookup |
| 32 | first texel loaded |
| 64 | first linear depth positive |
| 128 | current ray and first depth admit second projection |
| 256 | second clip point computed |
| 512 | second clip volume rejected |
| 1024 | second texel loaded |
| 2048 | second depth consistency test rejected |
| 4096 | second depth consistency test passed |

The observed atlas tiles are diagnostic. A rejected second point can move if its first stored depth changes. The next checkpoint needs a second integer replay of the same frame. Store world position XYZ, `reflect(-toward_eye, normal)` XYZ, shader `water_depth` and `depth_rate` before the first-depth early return. Join the frame, source, stock coverage, pixel and first-tap stage with the existing receipt. Preserve the reciprocal mirror's actual uniform matrices and water phase.

Always retain legal first addresses, including first taps that currently read sky. For every planar-eligible ray with `ray.y > 0` and `depth_rate > 0.001`, sweep the linear first depth `D` from `max(water_depth, 0)` through the finite RGBA16F stored maximum 65504, inclusive. Evaluate `t = (D - water_depth) / depth_rate` and clip the line `clip_from_world * (W + tR, 1)` against positive w, XY side planes and the oblique WGPU depth bounds `0 ≤ z ≤ w`. With positive w the projected path stays on one raster segment. Mark all touched tiles including outward roundoff and boundary cells. Nonfinite inputs and ambiguity near zero w or admission thresholds require the full affected scope. Compare the conservative union against the current prepared stock draw groups' full projected bounds and actual indexed instance counts. Unknown geometry, displaced material, open ownership and clipping ambiguity stay stock. The tap receipt alone provides neither the all-depth envelope nor an omission count.
