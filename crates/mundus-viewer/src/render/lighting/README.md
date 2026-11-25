# Main-eye lighting

[lighting.rs](../lighting.rs) applies effective lighting and tracks its prepass ownership so it can remove components added by the profile without disturbing other users.

- [volumetric_fog.rs](volumetric_fog.rs) checks device support, selects eligible sun and spot inputs, and applies fog to the main eye.
- [tests.rs](tests.rs) checks lighting component application, normal prepass ownership, and raster shadow filter reset.
