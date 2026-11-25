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

The interval is in main camera depth meters and must lie strictly inside the current overlapped C3 split. Verify the effective split for each control. The cap charges extra indices times the actual group instance count. Unsupported receivers, soft shadow paths, paired cards, and cooked shadow routes use the broad map.

Use the [held launch inputs](directional-resident-lod.md#native-qualification) and the same verified viewer and DLL in every arm. Run the commands from this directory with absolute input and output paths.

```text
python directional-resident-capture.py BASELINE A OUTPUT/A --category-pack CATEGORY_PACK --run-pin BINARY_JSON --five-degrees --receiver-depth-m 950 1200
python directional-resident-capture.py BASELINE B OUTPUT/B --category-pack CATEGORY_PACK --run-pin BINARY_JSON --five-degrees --receiver-depth-m 950 1200
python directional-resident-capture.py BASELINE A2 OUTPUT/A2 --category-pack CATEGORY_PACK --run-pin BINARY_JSON --five-degrees --receiver-depth-m 950 1200
python directional-resident-qualify.py OUTPUT receiver
```

A and A2 keep the same independent ordinary configuration as B. The runner applies the receiver record only to B. Caps default to 64 caster groups and 1,000,000 added index references. The reducer checks the actual light elevation, matched main and mirror submission, unchanged stock caster identities and ordinary source geometry, and the exact extra main C3 indexed work from admitted opaque draws. The receipt joins the standing capture’s mesh and app frames to the physical shadow view. It distinguishes a rejected receiver proof from nominated groups, fitting ready tiers, verified stock draws and admitted replacements. Zero admissions leave the experiment unconfirmed. Keep quiet timing separate from the optical captures.

The geometry-only reducer can qualify caster substitution. The stock C3 D32 readback is the light-space depth map. The route also saves the main-eye RGB frame, but no matching camera depth or world positions to isolate receiver pixels in the 950–1200 m interval. The caster receipts include stable pose/material identities but no world bounds or projected footprint details to independently verify which changed groups reach that interval.

## Terrain-backed receiver fixtures

The checked-in five-degree [ridge](coastal-five-degree-receiver.json) and [shore](coastal-five-degree-receiver-shore.json) files nominate an eye, terrain receiver and nearby control in the 1125–1250 m view-depth interval. Use the preceding command sequence with that interval and add **--receiver-fixture** with the selected JSON file in each arm. Confirm the current surface and optical support because the camera, terrain, vegetation or fitted shadow projection can change.

Run [directional-receiver-optics.py](directional-receiver-optics.py) on stock A first with **--stock-preflight 1125 1250**. Both opaque rays must hit within the fixture tolerance of the authored targets and inside the depth interval. Then compare all three arms with the same finite receiver band, physical view, sun, pack and linked mirror settings. Qualify unchanged stock main C2, mirror C2/C3, actual mirror color tiers and main color source tiers separately from the main C3 work.

The optics reducer joins matching camera depth and scene-linear HDR with the physical C3 projection, biased filter taps and terrain receiver positions. It distinguishes changed physical caster work from a changed comparison that actually reaches the receiver. Require a positive receiver response above the stock repeat and nearby-control variation before qualifying optical improvement. Keep timing separate.
