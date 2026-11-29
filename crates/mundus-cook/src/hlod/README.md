# HLOD and forest compilation

[hlod.rs](../hlod.rs) runs native recipe builds with validated inputs and output checks. Cache receipts follow the effective packed source. Source and derived output paths are kept separate so a build cannot overwrite its inputs.

- [forest_packets.rs](forest_packets.rs) reconciles authored CPU forest node packets against a checked effective source and verifies retained products before reuse.
- [forest_tiers.rs](forest_tiers.rs) calculates affected node closure, processes dependencies in order, and applies recipe grants to shared pose slabs. [Canopy and tier implementation](forest_tiers/README.md)
- [forest_preprocess.rs](forest_preprocess.rs) shares forest preprocessing across Game, the Editor, and offline tools. A full startup seals the selected content's product catalogue before acquisition. Scoped Editor requests regenerate changed roots through the same product writers.
- [forest_preprocess.rs](forest_preprocess.rs) prepares the effective forest before world streaming. Game, Editor, and the canopy CLI share the same checked pose, regional tier, visual, and canopy work. The complete startup inventory pins the exact mounted or private records read by acquisition. It includes grant splits and empty or declined fits so a subset of ready catalogue entries cannot certify a complete cook. The scoped Editor and CLI path updates one requested node.
- [forest_visual.rs](forest_visual.rs) resolves regional visual geometry from exact tier draw runs over current source slabs. The content key includes the recipe, effective donor geometry and albedo, and source membership and poses. World cooking stages the same checked product alongside the source pack. Worker authority follows the current request independently of the stored key.

[mundus-world HLOD](../../../mundus-world/src/hlod/README.md) owns shared schemas, visibility inputs, and publication receipts.
