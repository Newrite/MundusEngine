# First-party crates

- **mundus-vfs** resolves and publishes logical resources across loose directories and immutable packs. [VFS](mundus-vfs/README.md)
- **mundus-records** owns package and record identity, schemas, override resolution, compact resident snapshots and package publication. [Records](mundus-records/README.md)
- **mundus-game** owns the Portal Lab weapon contract and projects weapon cards from accepted definitions. The installed host gets descriptors from its profile's MREC packages. [Game module](mundus-game/README.md)
- **mundus-world** owns world and scene validation, the checked native catalogue, authoring edits, and shared builders and readers for derived products. [World](mundus-world/README.md)
- **mundus-cook** stages worlds and converts asset sources and derived products. [Cooker](mundus-cook/README.md)
- **mundus-viewer** hosts the Bevy runtime, rendering, streaming, and editor. [Viewer](mundus-viewer/README.md)

World code depends on the VFS for storage. The cooker and viewer consume the same world types. Bevy runtime and resource lifetimes belong to the viewer.
