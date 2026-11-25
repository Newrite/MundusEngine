# HLOD and forest compilation

[hlod.rs](../hlod.rs) runs native recipe builds with validated inputs and output checks. Cache receipts follow the effective packed source. Source and derived output paths are kept separate so a build cannot overwrite its inputs.

- [forest_packets.rs](forest_packets.rs) reconciles authored CPU forest node packets against a checked effective source and verifies retained products before reuse.
- [forest_tiers.rs](forest_tiers.rs) calculates affected node closure, processes dependencies in order, and applies recipe grants to shared pose slabs. [Canopy and tier implementation](forest_tiers/README.md)

[mundus-world HLOD](../../../mundus-world/src/hlod/README.md) owns shared schemas, visibility inputs, and publication receipts.
