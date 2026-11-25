# RTGI skin pose binding

[deformed_skin.rs](../deformed_skin.rs) leases the pose associated with the current raster palette. [raster.rs](raster.rs) observes the last sampler-visible skin atlas and revokes that physical allocation when the pose becomes invalid.
