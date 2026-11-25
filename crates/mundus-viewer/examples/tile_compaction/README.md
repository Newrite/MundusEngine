# Shadow tile compaction fixture

The [example](../c3_tile_compact.rs) compares GPU compaction and packed raster
against known coverage inputs.

- [inputs.rs](inputs.rs) builds the fixture cases and candidate ranges.
- [gpu.rs](gpu.rs) dispatches compaction and reads status, counts, and timing.
- [raster.rs](raster.rs) submits the compacted work and compares depth
  readback against the reference.
