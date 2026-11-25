# Forest node packets and tiers

[codec.rs](codec.rs) owns the versioned CPU packet body and checked reopening. Source receipts and live request fences stay separate from body bytes. [tier.rs](tier.rs) plans and verifies draw layouts for 256, 512 and 1024 m coverage over canonical 256 m pose slabs. Several tiers can reference the same slab instead of duplicating pose rows.

Shared membership is in [node_packet.rs](../node_packet.rs). [Publication](../service/node_packet/README.md)
