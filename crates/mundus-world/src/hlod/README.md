# Shared spatial HLOD

[hlod.rs](../hlod.rs) builds checked spatial membership and reconciles placement shards. Derived products carry source evidence so the viewer can check whether they still cover the current authored inputs. Selection policy and coverage proof are distinct from render allocation.

- [node.rs](node.rs) defines aligned spatial addresses.
- [placement_contributions.rs](placement_contributions.rs) derives 128 m leaf membership from authored static placements. [cache.rs](cache.rs) serializes reconciled shard inputs.
- [selection.rs](selection.rs) applies distance bands to the tree using current child or proxy readiness receipts.
- [donors.rs](donors.rs) resolves the selected mesh tier and its complete surface against the effective packed stack. [Donor geometry](donors/README.md)
- [forest_geometry.rs](forest_geometry.rs) checks current donor fingerprints and shared per-asset ranges. Several spatial tiers can reuse one range when further reduction would lose coverage. [forest_canopy.rs](forest_canopy.rs) owns position-only shadow canopy fit receipts, and its [catalogue](forest_canopy/catalogue.rs) certifies complete cell and base coverage from the current packed source without opening a visual tier.
- [Visual forest geometry](forest_visual/geometry.rs) reconstructs an opaque indexed surface from an aligned sparse density field. It consumes rigid effective donor draws and returns region-local bounds and a representative albedo. The caller owns source membership and publication authority. Geometry crosses region boundaries naturally, with no neighbouring product dependency.
- [forest_visual/geometry.rs](forest_visual/geometry.rs) reconstructs compact opaque geometry from effective far donors and rigid source poses. Coverage and storage are supplied by the regional build caller.
- [node_packet.rs](node_packet.rs) owns node membership, draw buckets and source proofs. [Packet format and tiers](node_packet/README.md)
- [service.rs](service.rs) reconciles current inputs and publishes native derived products. [Publication](service/README.md)
- [tests.rs](tests.rs) exercises spatial membership and reuse across override and source changes. [Packet integration tests](tests/README.md)
