# Mixed-tier shadow fixture

The [example](../c3_tile_mixed.rs) checks that packed raster uses the effective
stock caster tiers.

- [input.rs](input.rs) selects a cooked placement case and builds its stock
  mesh geometry and tier ranges.
- [raster.rs](raster.rs) renders the expected tile and the negative control
  for comparison with stock depth.
