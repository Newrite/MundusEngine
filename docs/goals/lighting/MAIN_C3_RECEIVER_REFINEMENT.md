# Main C3 receiver refinement

The broad directional maps use ready coarser substitutions for main and reflected cascades. The optional main C3 exception can restore detail on an individual opaque caster group whose world bounds can influence a narrow receiver interval. It uses the existing live receiver-culling traversal and qualifies the actual stock depth-only draw, mesh, material, and model rows for that view. The caster bounds must overlap the guarded receiver footprint in the light plane and reach its minimum biased reverse-Z depth. The target must be a ready authored tier with a matching layout. A group outside the interval, a stale draw, or an unsuitable tier keeps the broad map.

Enable `exterior_shadows.c3_receiver_culling` and `static_shadow_lod.independent_resident_lods`, then add the optional record inside `static_shadow_lod`:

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

For a matched native proof, compare the same West hold with the record absent and present, then remove it for a second control. Join the capture's `main C3 near receiver refinement` nominated, admitted, and added-index counts to the physical main C3 depth and workload receipts. Check the receiver interval's shadow silhouettes and measure retained broad substitutions. Main C2 and reflected C2/C3 are independent controls. Keep quiet timing separate from the optical capture.
