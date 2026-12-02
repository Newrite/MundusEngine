# First-party crates

- **mundus-vfs** resolves and publishes logical resources across loose directories and immutable packs. [VFS](mundus-vfs/README.md)
- **mundus-records** owns package and record identity, headless schemas, override resolution, packed catalogs and authoring publication. [Records](mundus-records/README.md)
- **mundus-game** registers the Portal Lab game profile and reads weapon definitions. Both CLI tools and the viewer use the same headless registration. [Game module](mundus-game/README.md)
- **mundus-world** owns checked world records, authoring edits, and shared builders and readers for derived products. [World](mundus-world/README.md)
- **mundus-cook** stages worlds and converts asset sources and derived products. [Cooker](mundus-cook/README.md)
- **mundus-viewer** hosts the Bevy runtime, rendering, streaming, and editor. [Viewer](mundus-viewer/README.md)

World code depends on the VFS for storage. The cooker and viewer consume the same world types. Bevy runtime and resource lifetimes belong to the viewer.
