# Directional forest consumers

[directional.rs](../directional.rs) selects caster groups for each directional recipient from the shared forest source and model bank. A cut replaces stock queue entries only when the render world commits its ready draw in the same physical pass.

- [capture.rs](capture.rs) checks live ECS eligibility and material and texture bindings against immutable source and model row proofs.
- [canopy.rs](canopy.rs) binds current regional geometry to the complete canonical stock rows. Page revisions and source component changes invalidate the retained roster. Material LOD changes resolve through the authored surface binding. The primary C3 pass selects a disjoint regional cut at its current texel pitch and falls back to stock wherever a ready region is unavailable.
- [visibility.rs](visibility.rs) replays stock visibility using the submission receipt for the exact recipient and member scope.
