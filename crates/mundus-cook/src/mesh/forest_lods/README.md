# Far forest mesh series

The forest cooker resolves the geometry and surface of the effective Asset LOD 2. It ranks disconnected components by their projected contribution to the canopy. Connected crowns and small donors use attribute-aware simplification and compare projected coverage against the stock tier from multiple angles. When a candidate fails to reduce work within its coverage target, spatial tiers share the previous acceptable range. Exact stock fallbacks reuse the resident source mesh for rendering.

[silhouette.rs](silhouette.rs) implements the offline coverage probes. [reconcile.rs](reconcile.rs) verifies winning input fingerprints and repairs stale products in a private pack. [Reconciliation tests](reconcile/README.md) · [Mesh recipes and build](../forest_lods.rs)
