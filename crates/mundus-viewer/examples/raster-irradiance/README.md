# Raster irradiance fixture

- [main.rs](main.rs) drives GPU captures and checks stock mesh and terrain
  lighting while coverage volumes are bound, replaced, or retired.
- [field.rs](field.rs) initializes test geometry and dispatches the ray update.
  [update.wgsl](update.wgsl) writes the irradiance volume consumed by raster.
