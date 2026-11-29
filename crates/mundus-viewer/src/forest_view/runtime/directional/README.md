# Directional forest consumers

[directional.rs](../directional.rs) selects caster groups for each directional recipient from the shared forest source and model bank. A cut replaces stock queue entries only when the render world commits its ready draw in the same physical pass.

- [capture.rs](capture.rs) checks live ECS eligibility and material and texture bindings against immutable source and model row proofs.
- The [regional controller](../../../forest_tier_startup/regional.rs) acquires the prepared catalogue and tracks C3 page membership. Other cascades and secondary eyes retain their own demands.
- [visibility.rs](visibility.rs) replays stock visibility using the submission receipt for the exact recipient and member scope.
