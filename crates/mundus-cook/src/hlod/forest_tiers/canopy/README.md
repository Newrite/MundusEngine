# Canopy donor and occupancy processing

- [donors.rs](donors.rs) reads checked donor geometry and material alpha, transforms instances, and fits crown inputs.
- [memory.rs](memory.rs) estimates donor and working bytes for admission.
- [occupancy.rs](occupancy.rs) builds the voxel occupancy and extracts a position-only surface.
- [projection.rs](projection.rs) evaluates holdout views of the generated surface against its donors.

The compilation and publication boundary is in [canopy.rs](../canopy.rs).
