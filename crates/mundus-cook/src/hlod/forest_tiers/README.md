# Forest tier compilation

[canopy.rs](canopy.rs) cooks an opaque, sun-independent canopy from the current authenticated canonical forest slabs. Its read and working memory grants constrain staging. It publishes only against the checked predecessor and has holdout checks for the approximation. [Canopy sources and occupancy](canopy/README.md)

[tests.rs](tests.rs) covers dependency closure, moves, and canonical product reuse. [Tier policy](../forest_tiers.rs)
