# Records implementation

- [Identity](identity.rs) owns wire names, u32 local numbers, ledger exhaustion/retirement and package slots. PlacementKey shares package allocation with RecordKey and gives bulk placement consumers a distinct type.
- [Schema registry](schema.rs) owns field types, limits, component composition, revision pins and generic traversal of references. [KDL schema files](schema/kdl.rs) compile to the same descriptors that are embedded in packed packages.
- [Authoring](authoring.rs) imports and exports package operations and values in KDL.
- [Binary format](mrec.rs) reads the section directory and typed values and writes deterministic packages. [Wire specification](../../../docs/records-binary.md)
- [Resolution](resolution.rs) applies package ordering and whole-operation precedence and checks the winning reference graph. Handles carry a weak generation association and a packed key.
- [Storage](storage.rs) assembles a complete resident generation, exposes borrowed values and stages an Editor publication. An old generation remains accessible to its readers during a replacement.
- [Resident values](resident.md) describes the value slabs, text pool, checked field handles and borrowed views. [Implementation](resident.rs)
