# Native shadow depth probes

[depth_probe.rs](../depth_probe.rs) captures the actual cascade owned by a view on the requested frame. Identity must follow the physical view and its prepared draws.

- [witnesses.rs](witnesses.rs) joins capture identities and preserves unknown entries in the output ledger.
- [cohort_partition.rs](cohort_partition.rs) partitions the current C3 stock phase or its committed seed for capture.
- [standing.rs](standing.rs) observes the verified stationary hold. [Standing capture modules](standing/README.md).
- [terrain_omission.rs](terrain_omission.rs) validates and retains a completed terrain omission proof while physical inputs match. [Terrain snapshots](terrain_omission/README.md).
