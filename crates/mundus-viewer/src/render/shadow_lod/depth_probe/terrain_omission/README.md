# Terrain omission snapshots

[snapshot.rs](snapshot.rs) gathers bounded samples from the ordinary shadow passes while the [terrain omission probe](../terrain_omission.rs) still owns the current seed. Samples expire with the seed.
