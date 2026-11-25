# Cooker integration tests

- [editor_round_trip.rs](editor_round_trip.rs) cooks loose and packed worlds with sparse edits and checks parity and incremental reuse.
- [placement_pages.rs](placement_pages.rs) checks nonoverlapping home ownership, cooked metadata, and independently readable pages.
- [mesh_converter.rs](mesh_converter.rs) verifies generated LODs, tangents, skin bounds and the input checks.
- [texture_converter.rs](texture_converter.rs) covers filtering and byte layout across texture formats.
- [hlod.rs](hlod.rs) checks derived publication and source identity. [Coastal fixture inputs](../../../data/README.md#opt-in-coastal-regression-inputs)
