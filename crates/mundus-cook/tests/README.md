# Cooker integration tests

- [editor_round_trip.rs](editor_round_trip.rs) cooks loose and packed worlds with sparse edits and checks parity and incremental reuse.
- [records.rs](records.rs) exercises the ordinary cook and standalone packed records overlay. It checks gameplay-only reuse, both material bindings, physical texture replacement, rollback after a rejected override, and separate handling of damaged native inputs and derived products.
- [placement_pages.rs](placement_pages.rs) checks nonoverlapping home ownership, cooked metadata, and independently readable pages.
- [mesh_converter.rs](mesh_converter.rs) verifies generated LODs, tangents, skin bounds and the input checks.
- [texture_converter.rs](texture_converter.rs) covers filtering and byte layout across texture formats.
- [hlod.rs](hlod.rs) checks derived publication and source identity. [Coastal fixture inputs](../../../data/README.md#opt-in-coastal-regression-inputs)
