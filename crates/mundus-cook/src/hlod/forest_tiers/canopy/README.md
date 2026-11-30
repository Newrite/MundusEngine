# Canopy donor and occupancy processing

- [donors.rs](donors.rs) reads checked donor geometry and material alpha. A local subcell grid retains distinct surface samples for each material cohort before any placements are expanded.
- [memory.rs](memory.rs) estimates donor and working bytes for admission.
- [occupancy.rs](occupancy.rs) unions fitted crown volumes or sampled source surfaces in a regional sparse grid. A paired-heightfield candidate closes only single-cell vertical gaps in occupied columns. Greedy faces eliminate interior and coplanar edges without bridging empty columns or flattening terrain relief.
- [projection.rs](projection.rs) samples directional coverage through masked and opaque sources on independently phased lattices. The same source result serves every candidate in that direction. Filter footprints use the recipe's certified texel pitch, with separate limits on missing coverage, added coverage, filled gaps, and filtered density error. The lowest-triangle candidate within the quality and savings limits wins. Receiver depth and temporal stability are checked against native shadow captures.

The compilation and publication boundary is in [canopy.rs](../canopy.rs).

The full offline command assembles one standalone canopy catalogue over the qualified fits. A region records the exact placement pages in each source cell and counts for complete base cohorts. Current donor and page fingerprints allow the viewer to withdraw affected regions before any mesh-body read. Re-running the command against the same prepared store reuses the fit receipts and position payloads. A single-node cook updates that catalogue entry using the same publication marker.

Each fit batch reopens the outcomes it just committed. A newer catalogue that supersedes a verified tier prerequisite or a committed outcome signals a retry from current tier inputs. An outcome missing from its own committed catalogue is a validation error.
