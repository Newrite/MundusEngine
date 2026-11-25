# Forest packet batches and canopy

[batch.rs](batch.rs) stages and publishes node packets with their enclosing manifest. [canopy.rs](canopy.rs) checks and publishes canopy products through the same store. Derived receipts tie each product to its authenticated source and applicability. [Store](../node_packet.rs) · [Canopy schema](../../forest_canopy.rs)
