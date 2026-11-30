# HLOD and forest compilation

[hlod.rs](../hlod.rs) runs native recipe builds with validated inputs and output checks. Cache receipts follow the effective packed source. Source and derived output paths are kept separate so a build cannot overwrite its inputs.

- [forest_packets.rs](forest_packets.rs) reconciles authored CPU forest node packets against a checked effective source and verifies retained products before reuse. Publication conflicts reopen the store and retry. The committed catalogue digest distinguishes a superseded readback from a missing packet in the writer's own catalogue.
- [forest_tiers.rs](forest_tiers.rs) calculates affected node closure, processes dependencies in order, and applies recipe grants to shared pose slabs. [Canopy and tier implementation](forest_tiers/README.md)
- [forest_preprocess.rs](forest_preprocess.rs) prepares the effective forest before world streaming. Game, Editor, and the canopy CLI share the same checked pose, regional tier, visual, and canopy work. A full preparation checks physical private shards before reusing the inventory. Contending finishers coordinate recovery in the private store so they can reopen it and repair only windows with changed dependencies. Preparation publishes the inventory and its catalogues together and pins the checked backing for acquisition, including grant splits and empty or declined fits. Scoped requests regenerate changed roots through the same product writers.
- [forest_visual.rs](forest_visual.rs) resolves regional visual geometry from exact tier draw runs over current source slabs. The content key includes the recipe, effective donor geometry and albedo, and source membership and poses. World cooking stages the same checked product alongside the source pack. Worker authority follows the current request independently of the stored key.

[mundus-world HLOD](../../../mundus-world/src/hlod/README.md) owns shared schemas, visibility inputs, and publication receipts.
