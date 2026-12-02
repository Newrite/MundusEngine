# Portal Lab game module

The [module](src/lib.rs) owns WeaponDefinition and the card read by Game. Its headless registration entry point assembles the native and game descriptors for the cooker, Editor and Game. The visual reference targets the world module's BaseObject export. Reading the definition does not request the mesh or any placement.

The [fixture](../../data/portal-lab/records/package.json) binds the same surface to sculpture and obelisk. Gameplay fields live in the weapon record. Their meaning is private to this module.
