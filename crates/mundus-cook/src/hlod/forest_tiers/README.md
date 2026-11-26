# Forest tier compilation

[canopy.rs](canopy.rs) cooks an opaque, sun-independent shadow proxy for the current masked forest draws. It reads the canonical slabs and their selected mesh and material tiers. Opaque tree tiers use the regular shadow bindings. Read and working memory grants constrain staging. Publication checks the predecessor, and held-out projections measure the approximation. [Canopy sources and occupancy](canopy/README.md)

[tests.rs](tests.rs) covers dependency closure, moves, and canonical product reuse. [Tier policy](../forest_tiers.rs)
