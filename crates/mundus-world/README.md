# World records and authoring

The crate owns versioned records, validation, spatial queries, authoring transactions, and shared codecs for derived world products. It is independent of Bevy. Its [source map](src/README.md) leads to the owning implementation. [Integration tests](tests/README.md) and [headless tools and corpora](examples/README.md) cover the public API.

Open the index through `WorldIndex::from_bytes`. It declares an authoring or cooked representation. Load scene records by their declared logical keys on demand and check each against the index to validate its terrain representation, references, and bounds. The checked types and their version constants define the schema. [Index and scenes](src/records.rs)

Mount `data/portal-lab` as a loose authoring root for the original two-space demo. The courtyard spawn faces a portal along −Z, and the observatory opens toward +X. The sparse user layer stores edits against stable IDs. It is a separate input to the editor and cooker. [Authoring](src/authoring/README.md) · [Demo records](../../data/portal-lab) · [Cooker commands](../mundus-cook/README.md)
