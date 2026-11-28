# Viewer configuration

Pass `--config PATH` at startup. Supply the fields you want to change. Unknown fields, invalid types and invalid combinations fail during option or settings validation. CLI overrides apply after loading the file. [Parser and validation](../crates/mundus-viewer/src/config.rs)

| File | Intended workload |
| --- | --- |
| [viewer.json](viewer.json) | Small-window Portal Lab run with explicit streaming and terrain budgets. |
| [viewer-exterior-stress.json](viewer-exterior-stress.json) | Restricted terrain budgets for the generated exterior stress corpus. |
| [viewer-coastal-highlands.json](viewer-coastal-highlands.json) | Coastal Highlands palette, camera range and static mesh batches at 3440×1440. |
| [viewer-coastal-continental.json](viewer-coastal-continental.json) | Continental camera range, forest LOD policy, four shadow cascades and water/grass settings. |

Repeat `--pack DIR` and `--loose DIR` in mounting order. Later mounts win. Use `--editor DIR` with authored source to save edits. VFS `settings/` keys travel with the world. An explicit viewer `lighting` block takes precedence over the saved editor lighting profile, then mounted profiles and the default Low profile. Presets come from `settings/lighting-presets.json`. [Authored defaults](../data/viewer-quality/settings/lighting-presets.json) · [Lighting](../docs/lighting/README.md)

`memory.streaming_limit_bytes` sets a streaming cap for controlled runs. Read limits bound work in flight, time budgets bound work started in an update, and render acknowledgments govern when a replacement becomes visible. Include `window.present_mode` and `window.resolution` in frame-time comparisons. [Residency](../docs/residency.md) · [Measurement](../docs/performance.md)

Authenticated cooked worlds acquire dormant 1024 m forest products in a heading-independent radius after live room coverage, using spare workers and shared memory admission. Set `coarse_visual_retention` explicitly to collect retention receipts. Use `local` for a view-driven control, `wider` for the production policy, or `worldspace` for a whole-catalogue capacity experiment. All three modes use the same residency owner and live cut selection. [Coarse geometry ownership and receipts](../crates/mundus-viewer/src/forest_tier_startup/README.md)

## Main-view forest LOD

By default the viewer uses each regional canopy tier's entry and exit distances
from the mounted `settings/forest-spatial-bands.json`. Coastal development
and benchmark packs use 600/550 m for 256 m, 1500/1400 m for 512 m and
4000/3700 m for 1024 m. Distances measure from the nearest point of the
canonical group bounds.

Set `main_forest_regional_lod` in the viewer config to override individual
regional tiers. An override requires both distances. For example, this
profile keeps the per-tree representations farther into the view.

```json
"main_forest_regional_lod": {
  "cell_256": { "enter_meters": 1333.3333333333333, "exit_meters": 1233.3333333333333 },
  "cell_512": { "enter_meters": 2666.6666666666665, "exit_meters": 2466.6666666666665 }
}
```

The spatial bands still control the per-tree frontier and its prefetch.
`main_forest_distance_lod` sets individual mesh LODs. Benchmark output
includes `forest_lod_settings.json` with the resolved settings.

## Optional builds

- `tracy` adds on-demand loopback tracing. Pass `--tracy` or set `profiling.tracy` and connect a matching Tracy capture client.
- `allocator-mimalloc` selects the alternative viewer allocator at build time.
- `dlaa` enables NVIDIA NGX. Set `dlaa` to true in the viewer file. On Windows the build needs the DLSS and Vulkan headers, `DLSS_SDK`, `VULKAN_SDK` and libclang. Put the release `nvngx_dlss.dll` beside the binary. The `rtgi-reference` example also needs `nvngx_dlssd.dll` beside its executable. [Pinned integration instructions](https://github.com/bevyengine/dlss_wgpu/tree/abcb93452dc548a6f0061e106d1f058511bb02b6#downloading-the-dlss-sdk)

Use `cargo run --locked -p mundus-viewer -- --help` for route, capture and launch options. [Viewer source map](../crates/mundus-viewer/src/README.md)
