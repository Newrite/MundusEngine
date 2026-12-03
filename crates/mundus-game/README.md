# Portal Lab game module

The [game module](src/lib.rs) owns the meaning of WeaponDefinition and the card shown in Game. It projects the card from a borrowed resident view using stable field IDs and checks the visual reference against the native ObjectDefinition contract. The retained card carries stable keys so callers can use it outside the borrowed read. A visual definition may have zero or more world-local bindings. Reading a weapon remains independent of geometry, placement residency and open rooms. The Editor inspector also understands types exported by newly installed packages through their compiled descriptors.

The fixture binds one Material to sculpture and obelisk. Gameplay fields live in the weapon record. The [installed example](../../docs/records-installation.md) describes the Core and Game packages and shows how to launch them.
