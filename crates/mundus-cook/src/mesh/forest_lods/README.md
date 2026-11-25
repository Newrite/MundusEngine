# Far forest mesh series

[silhouette.rs](silhouette.rs) uses deterministic projected coverage probes from source geometry and mip-zero alpha to select geometry. [reconcile.rs](reconcile.rs) validates winning inputs and repairs only stale products in a private pack. Its [regression test](reconcile/README.md) checks the reuse boundary. [Mesh recipes and build](../forest_lods.rs)
