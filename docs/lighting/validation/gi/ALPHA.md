# RTGI mask coverage for static rigid draws

A selected cooked rigid mesh can use its authored base-color alpha mask during both hardware ray queries. Set the existing `ray_irradiance.rigid_albedo_material` to the base-object ID. This bounded implementation can bind the raster texture and per-corner UV/normal table of one selected material per active field. It handles direct immutable page draws. Batched, animated, wind-deformed, translucent and two-sided raster paths require additional geometry/material witnesses.

## Coverage contract

- The page ticket records the selected base's actual material handle for every matching direct draw and verifies its mesh against the stream's original LOD0 handle. The field requires ready, current tickets and one unambiguous material. A batched page has no independent mask draw certificate.
- The prepared material must use the authored RGB with unit alpha, exact Mask cutoff, UV0, identity UV transform and ordinary single-sided back-face culling, with no displacement, transmission, normal map or metallic response. The stream must have a complete RGBA8 sRGB mip chain starting at source mip zero, the default full view and the matching isotropic raster sampler with equal min/mag filtering. The sRGB view leaves alpha linear.
- Source image ID, texture, view, sampler and prepared material are joined before tracing and checked across updates. Bevy can rewrite the same physical texture without changing those IDs. The selected mask tracks extraction for its resident and in-flight allocations and rejects same-handle modifications/reuploads until a fresh allocation arrives.
- Only certified mask geometry gets nonopaque BLAS flags. Opaque and mask instances sharing source vertices use different BLAS keys. An unqualified mask or blend in a paged scene adds its authoritative placement bounds to unknown regions. This covers possible changes to the geometric footprint when the exact raster LOD is unavailable. The nonpaged loader conservatively declines unsupported geometry.
- At a candidate hit, the ray interpolates the cooked UVs with hardware barycentrics and samples the actual bound raster texture at each resident mip. All alpha values below cutoff establish a hole. All values at or above cutoff establish a covered triangle if its geometric face matches the viewed side, including the light-facing side on the sun segment. Different mip classifications or an unsupported face are unknown. The nearest ambiguous distance survives the unordered candidate loop and prevents certification past that point. A closer definite blocker can still win. The plain shader treats any unexpected nonopaque candidate as unknown.
- Covered front-facing mask donors use the same diffuse RGB, smooth-normal and cosine calculation as the selected opaque material. Coverage consistency across mip levels applies to alpha. The diffuse estimator samples RGB at explicit mip zero as in the existing opaque path. The atlas owner, write, publish and retirement rules are unchanged.

## Work and native check

There is no second texture upload. The selected mesh costs 24 bytes per indexed corner for existing UV0/normal storage. A separately needed opaque BLAS for the same geometry is charged as another product. The physical page acknowledgement and image watch remain bounded by the existing budgets, with two tracked image handles. A candidate costs up to one texture sample per level of the actual texture and exits on the first disagreement. Hardware traversal cost depends on the intersected geometry. The material diagnostic buffer and its asynchronous copy are 80 bytes. The plain shader uses six storage buffers and the optional textured shader uses eight. Count concrete candidate evaluations, trace batch tails, BLAS residency, copies, and image-replacement latency in the native budget.

Preserve the actual camera, sun, pack indexes, mesh LOD, pose, mask, generation, sampler and completed readback. Run on a page of independent draws with a certified full-resolution streamed mask. Record `ray_irradiance alpha_candidates` for holes/confirmed/mip-unknown/side-unknown, `albedo_hit` for covered donors, GPU ray counters, raster depth and the fixed receiver HDR controls. Counts are traversal events, including candidates superseded by a nearer hit. They are not unique final ray outcomes.

| Input | Required observation |
| --- | --- |
| Same geometry with opaque material, then uniform covered alpha | Same front-facing closest hits, sun visibility and incident RGB; mask confirms candidates |
| Cutout before a lit donor, then before a solid blocker | Hole permits the following donor/blocker; matched receiver and negative control are registered |
| Checker whose fine and coarse alpha straddle cutoff | Unknown ray at the ambiguous candidate. A closer proven blocker still occludes |
| Back-facing card, unsupported two-sided state, blend, coarse mesh or missing mip zero | Unknown receiver contribution where the unsupported region could intervene |
| Same-image overwrite, fallback texture, rebind and new generation | Withdrawal precedes use of stale alpha; only a fresh validated source/view can restore coverage |
| Dense overlapping crowns and fast page churn | Trace/AS costs, peak resource use, first valid receiver latency and dropped samples reported independently |

## Paged Wall inputs

[prepare_alpha.py](prepare_alpha.py) generates the opaque, covered, holes, ambiguous and batched source variants and their analytic oracle. Cook each source with the current **mundus-cook --placement-pages**. The fixture shares the [Wall](WALL.md) donor and receiver setup. The single-sided direct mask and second donor live on a separate placement page so the receiver can use normal batching.

The matched native arms keep the mask's full chain, texture view, sampler, selected source, raster depth, completed field generation and same-eye HDR receipt. The independently reconstructed UV and base-color sample can identify a wrong donor or unbound mip even when hit counts agree. The coarse-tail negative control needs an observable covered surface backed by a physical texture whose first resident mip is above zero. Use current shared residency to construct and confirm that state before comparing the arms.

Use [compare_alpha.py](compare_alpha.py) to verify the generated inputs and compare compatible native receipts when all controls are present. Shader validation and packing tests cover source-level behavior. The optical gate covers one selected direct card. Rebinding after a same-handle image write, dense authored batched canopies and performance under page churn require separate native checks.
