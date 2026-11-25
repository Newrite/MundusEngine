# VFS integration tests

[pack.rs](pack.rs) covers full publication, layer resolution, ranges, corruption, and snapshot isolation. [delta.rs](delta.rs) covers manifest predecessors, aliases, removals, write grants, and repair of private derived data. The [synthetic I/O probes](../examples/README.md) exercise throughput independently of texture and mesh decoders.
