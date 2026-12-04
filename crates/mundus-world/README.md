# World records and authoring

The crate owns versioned records, validation, spatial queries, authoring transactions, and shared codecs for derived world products. It is independent of Bevy. Its [source map](src/README.md) leads to the owning implementation. [Integration tests](tests/README.md) and [headless tools and corpora](examples/README.md) cover the public API.

Open the v10 index through `WorldIndex::from_bytes`. Its required `record_bases` table binds world-local IDs to Records keys. Distinct local IDs may share one Records key while retaining separate spatial provenance. The accepted Records profile supplies a `NativeCatalog`. `NativeWorld` pairs that catalogue with the header and validates the binding order and used asset slots before admitting scenes. Scene and user-layer layouts remain v8. Load scenes by their VFS keys and check terrain representation, references, and bounds against the native world. [Index and scenes](src/records.rs) · [Native world](src/native_world.rs)

Mount `data/portal-lab` as a loose authoring root for the original two-space demo. The courtyard spawn faces a portal along −Z, and the observatory opens toward +X. The sparse user layer stores edits against stable IDs. It is a separate input to the editor and cooker. [Authoring](src/authoring/README.md) · [Demo records](../../data/portal-lab) · [Cooker commands](../mundus-cook/README.md)
