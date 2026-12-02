# Mundus cooker

Converts asset sources and stages a checked authoring world for publication. A packed cook can reuse checked scene and terrain products. A loose cook publishes a fresh directory. Published runtime inputs use the same world and VFS types as the viewer. [Source map](src/README.md) · [Integration tests](tests/README.md) · [Fixture generators](examples/README.md)

Run from the repository root.

```powershell
cargo run --locked -p mundus-cook -- data/portal-lab local-data/portal-lab
cargo run --locked -p mundus-cook -- --loose data/portal-lab local-data/portal-lab-loose
cargo run --locked -p mundus-cook -- --placement-pages data/portal-lab local-data/portal-lab-paged
```

Pass a separate user-layer directory as the optional final argument. `--authoring-provenance` requires an unedited cook to a pack with `--placement-pages` and records the source identity for the editor. See [main.rs](src/main.rs) for CLI dispatch and compiled product commands.

Repeat `--overlay <directory-or-pack>` to add source overrides to an ordinary cook in precedence order. The winning mesh and texture payloads are the inputs to [vegetation LOD generation](src/mesh/vegetation_geometry/README.md).

Use `--records-overlay` for packages that should participate only in record resolution. Cooker and Viewer use the same profile order. World mounts come first, records-only mounts follow, and the optional writable package comes last. Each group preserves its argument order even when flag types are interleaved. Declared package dependencies take precedence over this ordering. The writable directory can also carry existing placement edits. For distribution, `records-pack` publishes a standalone compact records overlay. Its required packages and references are resolved when the overlay is mounted with a world.

```powershell
mundus-cook records-pack data/portal-lab-records-mod local-data/portal-lab-mod-pack
mundus-cook --records-overlay local-data/portal-lab-mod-pack data/portal-lab local-data/portal-lab-with-mod
```

Pass a standalone manifest file to `records-pack` when the overlay consists of one package. The filename follows the usual VFS key rules. Renaming the file leaves the manifest's PackageId and every RecordKey intact.

The cook reports whether it built or reused the native surface product. A gameplay definition change leaves the verified surface product reusable. A change to a shared material or its referenced texture content invalidates its previous receipt.

```powershell
cargo run --locked -p mundus-cook -- texture base_color_srgb data/portal-lab-texture-sources/mosaic.png data/portal-lab/world/portal-lab/textures/mosaic.rgba8
cargo run --locked -p mundus-cook -- texture base_color_srgb data/portal-lab-texture-sources/solar.png data/portal-lab/world/portal-lab/textures/solar.rgba8
```

For remote sun visibility, use the same ordered source pack stack as the viewer, including any spawn override. Mount the generated pack after its sources and enable the opt-in `ray_irradiance.far_sun` setting. Missing or stale certificates leave remote sunlight unknown. [Horizon certificate](../mundus-world/src/sun_horizon/README.md)

```text
mundus-cook sun-horizon FRESH_PACK SPACE PAGE_X PAGE_Z BIN_METERS TABLE_BYTES SOURCE_PACK [OVERLAY_PACK ...]
mundus-cook sun-horizon-batch FRESH_PACK SPACE PAGES.json BIN_METERS TABLE_BYTES SOURCE_PACK [OVERLAY_PACK ...]
```

The [VFS packer](../mundus-vfs/README.md) publishes an already prepared namespace without transforming records.

Packed placement-page worlds with forest tier policy include regional visual forest meshes in the normal cook. A cook reuses products in its private content-addressed cache. To prewarm products for an existing packed world without recooking it, build a visual product overlay from the same ordered source packs and mount it last. `--node` selects one aligned 256, 512 or 1024 m address for inspection.

```text
mundus-cook forest-visual [--catalogue-only] [--node WIDTH X Z] OUTPUT_PACK SOURCE_PACK [OVERLAY_PACK ...]
```

A full forest visual cook emits a spatial catalogue alongside the mesh bodies.
Use `--catalogue-only` with the same effective source and the existing visual
product packs mounted to create a small sidecar. Mount that sidecar after those
inputs. It binds the exact placement index and geometry manifest. An override
that changes either identity leaves normal on-demand visual preparation available.


To prewarm a forest canopy cache, mount the same packed world and ordered overlays the viewer will use, including the effective canopy recipe. Pass the same `--hlod-cache` root to the cooker and viewer. A positional store path can also target a private node packet store directly. The cooker visits forest roots from packed placement metadata, publishes one dependency window at a time, and reuses current outcomes on restart. Oversized regional windows leave their parent on fallback and continue into the child tiers. Use `--node <width> <x> <z>` to limit the cook to one 256, 512, or 1024 m tier. [Canopy recipe and qualification](src/hlod/forest_tiers/canopy/README.md)

```text
mundus-cook forest-canopy [--node WIDTH X Z] --hlod-cache CACHE_ROOT SOURCE_PACK [OVERLAY_PACK ...]
```
