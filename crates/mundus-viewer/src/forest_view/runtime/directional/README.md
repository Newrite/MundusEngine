# Directional forest consumers

[directional.rs](../directional.rs) selects caster groups for each directional recipient from the shared forest source and model bank. A prepared cut can suppress stock work only after the matching physical group draws.

- [capture.rs](capture.rs) checks live ECS eligibility and material and texture bindings against immutable source and model row proofs.
- [canopy.rs](canopy.rs) binds current canopy products to complete masked stock draws.
- [visibility.rs](visibility.rs) replays stock visibility using the submission receipt for the exact recipient and member scope.
