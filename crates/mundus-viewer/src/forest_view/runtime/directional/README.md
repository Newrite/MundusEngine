# Directional forest consumers

[directional.rs](../directional.rs) selects caster groups for each directional recipient from the shared forest source and model bank. A cut replaces stock queue entries only when the render world commits its ready draw in the same physical pass.

Keep the same pending receipt for the same receiver and groups so a pipelined
render comparison can reach the selector. A committed loss keeps only its
comparison and source binding identities. This lets the selector leave the
rejected cohort out of model preparation until a relevant dependency changes.
The renderer checks the current caster geometry, alternatives and bindings
for its comparison route. A positive comparison still needs current draw
bindings and physical submission before it grants coverage.

Each physical view shares dependency observations between loss watches and
offers at the same render stage. The receipt lock protects publication only.
The allocator's content generation fences retained proxy backing, and the
shared source preparation path keeps its settled roster by live group identity.

- [capture.rs](capture.rs) checks live ECS eligibility and material and texture bindings against immutable source and model row proofs.
- The [regional controller](../../../forest_tier_startup/regional.rs) acquires the prepared catalogue and tracks C3 page membership. Other cascades and secondary eyes retain their own demands.
- [visibility.rs](visibility.rs) replays stock visibility using the submission receipt for the exact recipient and member scope.
