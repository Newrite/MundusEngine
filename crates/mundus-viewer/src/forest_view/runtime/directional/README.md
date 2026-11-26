# Directional forest consumers

[directional.rs](../directional.rs) selects caster groups for each directional recipient from the shared forest source and model bank. A cut replaces stock queue entries only when the render world commits its ready draw in the same physical pass.

- [capture.rs](capture.rs) checks live ECS eligibility and material and texture bindings against immutable source and model row proofs.
- [canopy.rs](canopy.rs) binds tier-window canopy products to canonical stock rows when an independent catalogue is unavailable. The [standalone regional controller](../../../forest_tier_startup/regional.rs) uses the packed source catalogue and incremental page membership in the ordinary C3 path.
- [visibility.rs](visibility.rs) replays stock visibility using the submission receipt for the exact recipient and member scope.
