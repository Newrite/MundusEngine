# Coastal water's current planar taps

This verification branch records one full-resolution frame of the authored planar water using the prepared stock draw, current reciprocal export binding and primary D32. The opt-in pipeline differs only in fragment output. It runs the same wave derivatives, material input, gloss, SSR and planar sampling branches. Two private integer attachments collect the surviving fragments without atomics in the fragment shader. A subsequent compute pass compacts the pixels into a capped 65,536-record buffer. The receipt requires equality with the native occlusion sample count to reject overdraw, overflow and missing pixel writes.

Use the existing three Coastal mounts, hybrid config, 3440 × 1440 DLAA and frozen viewer/DLL. Leave the stock authored-LOD policy off for intact producer evidence. Set `MUNDUS_PLANAR_WATER_VISIBILITY=238` and `MUNDUS_PLANAR_WATER_TAPS` to a fresh absolute path ending in `.bin`, then run the pinned `measure-standing.ps1` with `-Profile valley-still -Pitch -4 -Altitude 250`. Keep the paired JSON receipt and raw logs. The app frame must join a stationary west row with the same confirmed graphics submission, reciprocal camera IDs, mirror export followed by the primary view, and the same link generation. Diagnostics add a replay and readback, so use the timing arms without these variables.

Run `python reduce.py PATH.bin`. The 16-byte header is the little-endian u32 record count, u64 raster query count, and a reserved u32. Each 48-byte record is three groups of four little-endian u32 values:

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

The observed atlas tiles are diagnostic. In particular, a currently rejected second point can move if its first stored depth changes. Before measuring removable stock geometry, extend the receipt with the actual world point and reflected direction independent of the current first depth. For each planar-eligible fragment, sweep the ray over every admissible positive first export depth, intersect the interval with all homogeneous clip planes, and mark every intersecting atlas tile with outward-rounded projection bounds. Keep every first-tap tile as well. Reject crossing/nonfinite inputs or bound ambiguity by retaining their scope. Compare that conservative union against the current prepared stock draw groups' complete projected bounds and actual indexed instance counts. Unknown geometry, material displacement, open group ownership and clipping ambiguity stay stock. The tap receipt alone provides neither the all-depth envelope nor an omission count.
