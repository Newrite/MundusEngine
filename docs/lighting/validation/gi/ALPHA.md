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

## Archived Paged Wall native runner

Use a release viewer built from `4d1b55bd08243c936636fb5e69a7e70486122ba3`
for this recipe. The coarse-tail control requires that viewer's separate
texture budget. Current viewers share admission across streamed resources.

The fixture preserves Wall's camera, receiver and control pixels, sunlight, and probe lattice, with all space and placement coordinates moved +248 m in Z. The two deferred receiver panels and their sun blocker remain in page `[0, 0]`. Page `[0, 1]` contains the selected single-sided direct LOD0 card and a green opaque wall behind it. The card's rightmost screen-edge strip supplies ordinary mip demand while the centre and control pixels remain on their original panels. Both pages keep their normal draw readiness lease. The streamer checks the full base inventory against the page payload. Only pages containing the selected base participate in its mask-material proof, so unrelated receiver batching preserves the optical control.

The authored 8×8 RGBA8 chain includes 8×8, 4×4, 2×2 and 1×1 levels. All variants use the same RGB and per-vertex UV0. Opaque and covered controls share uniform alpha 255. The `holes` texture samples below cutoff 0.5 throughout its UV range, including its final alpha of 64. The `ambiguous` pair has the same transparent fine-level UV range, with a final alpha of 191. Its conflicting mip classifications withhold light at the card. The opaque donor behind a hole contributes green. The independent CPU oracle classifies the finite primary and sunlight segments and interpolates the centre probe lobe. It predicts `[126.96, 3.86, 1.40]` incident RGB in the opaque and covered arms, `[7.03, 150.92, 10.81]` in holes, and zero RGB with 0.497 coverage in ambiguity.

```powershell
python -B docs/lighting/validation/gi/prepare_alpha.py $Inputs
foreach ($case in @('opaque','covered','holes','ambiguous','batched')) {
    & $Cook --placement-pages "$Inputs/$case/source" "$Inputs/$case/pack"
    if ($LASTEXITCODE -ne 0) { throw "Cook failed in $case" }
}
pwsh -File docs/lighting/validation/gi/capture_alpha.ps1 -Viewer $Viewer -Inputs $Inputs -OutputDirectory $OutputDirectory
python -B docs/lighting/validation/gi/compare_alpha.py $Inputs $OutputDirectory
```

The runner uses Vulkan, the pinned release viewer and DLAA library, and the coordinator's exclusive native slot. It records fixture, pack, executable and script hashes, then captures muted, normal, normal, muted in each case. It also runs a negative control with the covered pack and a 100-byte texture GPU budget, which admits a physical coarse tail but cannot fit the 340-byte mip-zero chain. The `batched` pack adds a second instance of the selected card to exercise rejection on an actual batched page containing the mask.

The reducer joins the current completed raster-ready GI generation to its physical prepared texture, view and sampler, four-level source, candidate counters, and eight registered pre-DLAA HDR phases. Opaque and covered must match on the receiver and produce red transfer. Holes must produce green transfer, and ambiguity must leave the centre incident term zero while reducing directional coverage. On a lit selected hit the reducer reconstructs the UV from the independent triangle and hardware barycentrics and checks texture sRGB decoding, base RGB multiplication and cosine-weighted incident irradiance. Both negative controls must retain a bound conservative volume with unknown boxes and no alpha sampling of that generation. Record the coarse texture allocation and actual source mip even though the RT binding is rejected.

Naga parsing, validation, SPIR-V generation and geometry packing tests are source-level controls. This native gate covers the selected direct card, followed by a known blocker or donor within the certified field. Same-handle overwrite and repeated in-process fresh rebind require separate native edit evidence. Coverage and performance on authored batched canopies remain open.
