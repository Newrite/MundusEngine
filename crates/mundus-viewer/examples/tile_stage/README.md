# Shadow tile stage fixture

The [example](../c3_tile_stage.rs) compares a tile rendered from prepared
stock draws with the matching crop of an independent cascade.

- [scene.rs](scene.rs) creates the direct opaque and alpha-masked casters.
- [render.rs](render.rs) validates prepared draw bindings and encodes the
  cropped view.
- [readback.rs](readback.rs) copies and decodes GPU depth for comparison. The
  [mixed-tier example](../c3_tile_mixed.rs) also uses this readback.
