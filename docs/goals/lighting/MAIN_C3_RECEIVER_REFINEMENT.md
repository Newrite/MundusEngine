# Main C3 receiver refinement

The broad directional maps use ready coarser substitutions for main and reflected cascades. The optional main C3 exception can restore detail on an individual opaque caster group whose world bounds can influence a narrow receiver interval. It uses the existing live receiver-culling traversal and qualifies the actual stock depth-only draw, mesh, material, and model rows for that view. The caster bounds must overlap the guarded receiver footprint in the light plane and reach its minimum biased reverse-Z depth. The target must be a ready authored tier with a matching layout. A group outside the interval, a stale draw, or an unsuitable tier keeps the broad map.

Enable `exterior_shadows.c3_receiver_culling` and `static_shadow_lod.independent_resident_lods`, then add the optional record inside `static_shadow_lod`.

```json
{
  "near_receiver_refinement": {
    "receiver_depth_m": [950, 1200],
    "max_groups": 64,
    "max_added_index_references": 1000000
  }
}
```

The interval is in main camera depth meters and must lie strictly inside the current overlapped C3 split. The reference West control used C2 far at 1104.0076 m, overlap 0.2, and C3 far at 5800 m. Verify the active split for each control. The cap charges extra indices times the actual group instance count. Unsupported receivers, soft shadow paths, paired cards, and cooked shadow routes use the broad map.

For native qualification, use the [directional capture runner](../lighting-recovery/directional-resident-capture.py) with the same verified viewer and DLL in every arm.

```text
python directional-resident-capture.py RECOVERY A OUTPUT/A --category-pack CATEGORY_PACK --run-pin BINARY_JSON --five-degrees --receiver-depth-m 950 1200
python directional-resident-capture.py RECOVERY B OUTPUT/B --category-pack CATEGORY_PACK --run-pin BINARY_JSON --five-degrees --receiver-depth-m 950 1200
python directional-resident-capture.py RECOVERY A2 OUTPUT/A2 --category-pack CATEGORY_PACK --run-pin BINARY_JSON --five-degrees --receiver-depth-m 950 1200
python directional-resident-qualify.py OUTPUT receiver
```

A and A2 keep the same independent ordinary configuration as B. The runner applies the receiver record only to B. Caps default to 64 caster groups and 1,000,000 added index references. The reducer checks the actual light elevation, matched main and mirror submission, unchanged stock caster identities and ordinary source geometry, and the exact extra main C3 indexed work from admitted opaque draws. The receipt joins the standing capture’s mesh and app frames to the physical shadow view. It distinguishes a rejected receiver proof from nominated groups, fitting ready tiers, verified stock draws and admitted replacements. Zero admissions leave the experiment unconfirmed. Keep quiet timing separate from the optical captures.

The reducer can qualify the geometry change and report receiver optical evidence pending. The stock C3 D32 readback is the light-space depth map. The route also saves the main-eye RGB frame, but no matching camera depth or world positions to isolate receiver pixels in the 950–1200 m interval. The caster receipts include stable pose/material identities but no world bounds or projected footprint details to independently verify which changed groups reach that interval.

## West receiver result

Run `python directional-receiver-optics.py OUTPUT` from `docs/goals/lighting-recovery` on the matched five-degree capture. It writes `receiver-reprojection.json` with the physical C3 clip, reconstructed authored main clip, full volume bound, shader bias and jitter allowance, and D32 hashes. The full-volume comparison can rule out a receiver change. An overlap calls for reconstructed current receiver samples.

The native `dc041664` West capture admitted 35 opaque groups and added 295,818 index references. Main C2 and the linked mirror C2/C3 retained their existing workload. Only ten C3 D32 words changed, with no occupancy changes. Their reverse-Z values span 0.85788–0.89582. The complete 950–1200 m receiver volume reaches 0.19366 after bias and jitter allowance. Every changed stored depth therefore remains occluding on both arms for any receiver inside the band. This is a positive caster substitution and a negative receiver optical result.

## Terrain-backed receiver fixture

The version 1 fixture `coastal-five-degree-receiver.json` uses the packed Coastal scene, eye [4515, 400, 1940], and an opaque terrain target at [3675.96, 163.80963, 1144.91]. The eye looks 46.54 degrees from -Z toward -X and down 11.55 degrees. The receiver lies at 1179.81 m camera depth, inside the strictly C3-only 1125–1250 m band. The nearby control is 32 m to the right at comparable depth. These are author-supplied diagnostic positions outside the engine.

The fine packed terrain places the receiver in a changed comparison at archived light texel (535, 1010). A and B stored reverse-Z 0.89581835 and 0.89043432. The terrain surface and bias estimate place the comparison between them, and one neighboring Gaussian tap may differ after bias. The control's neighboring block contained no changed comparisons. Terrain alone leaves the center sightline clear. The new camera can change the stock C3 fit and snapping, and the live opaque depth can expose canopy occlusion. The archived placement only nominates the next capture.

Run the following in PowerShell from `docs/goals/lighting-recovery`, with paths set to the actual recovery directory, new output directory, mounted category pack and one native release binary pin.

```powershell
foreach ($arm in 'A','B','A2') {
    python directional-resident-capture.py $recovery $arm "$output/$arm" --category-pack $categoryPack --run-pin $binaryPin --five-degrees --receiver-depth-m 1125 1250 --receiver-fixture coastal-five-degree-receiver.json
}
python directional-resident-qualify.py $output receiver
python directional-receiver-optics.py $output
```

Keep the same physical device and linked mirror settings for all arms. The runner turns on existing mirror static draw receipts in every fixture arm. The physical reducer requires equal stock main C2, mirror C2/C3, actual mirror color tier counts, and the main color source-tier ledger. The optics reducer joins the named standing mesh/app/flight capture to the C3 pass, opaque main/prepass depth equality, reconstructed current world hits, jittered main clip, and linear main-eye HDR. It reports current projected C3 center and bias/filter-neighbor support for the receiver and the nearby control. A receiver HDR change must exceed both stock-repeat and nearby-control deltas. A matched physical change with no optical support, a ray hitting the wrong surface, and an absent live mirror are distinct unconfirmed outcomes.

### Native terrain attempt

The `a0cb4edc` A/B/A2 fixture returned two matching main/prepass opaque hits. The receiver ray hit [3764.078, 189.235, 1228.4127] at 1055.78 m, 124.03 m ahead of its authored surface. The control hit [3762.463, 187.57625, 1186.4446] at 1085.54 m, missing by 93.29 m. Measured depth and scene-linear HDR matched in all three arms. B admitted 64 opaque groups and added 607,260 index references, matching the 202,420-triangle main C3 increase. C2, mirror C2/C3, and mirror color tier counts matched.

All 41 changed D32 words remained occluding throughout the authored interval. Their reverse-Z values span 0.355418–0.393414. The guarded 1125–1250 m receiver volume reaches 0.145214. Stock A/A2 D32 matched bitwise. The strict caster reducer refused 52 rigid and 12 batchable Alpine snag rows in each arm because their keys were missing. Its diagnostic report still retains the matched physical counts and optical negative. A fresh capture with the verified default-image witness is needed to certify the full caster roster.

### Optional lower shore preflight

`coastal-five-degree-receiver-shore.json` positions the eye at [1750, 1050, 1350] and aims 43.23 degrees from -Z toward -X, down 61.37 degrees, at a packed terrain receiver near [1365.83, 22.61, 941.37]. Its view depth is 1170.51 m. The nearby terrain control is at 1175.76 m. The packed fine terrain leaves 12.22 m of clearance over the center ray at least 20 m from the receiver and 37.14 m at least 64 m away. Those distances exclude nearer vegetation and other opaque blockers.

In the actual `a0cb4edc` shadow map, the terrain receiver is 13.99 m and 12.34 m inside the two stored depths of changed texel (1325, 859), in light-axis meters. The estimated normal/depth bias is 8.91 m toward the light. One comparison in the biased neighboring block can change in the archive. The nearby control has zero such comparisons. Those values nominate a potential receiver. A new fitting/snapping and visibility result still determines the actual comparison.

Use the existing fixture command with the shore JSON and the same 1125–1250 m interval. Start with stock A and run `python directional-receiver-optics.py $output --stock-preflight 1125 1250` before capturing B and A2. The preflight requires both actual opaque hits within 5 m of the authored points and inside the interval. Keep the policy opt-in until a matched run has a complete caster roster, both actual surfaces inside the authored band, a changed C3 comparison near the receiver with an unchanged nearby control, an HDR delta above A/A2 variation, and an acceptable independent quiet frame cost.
