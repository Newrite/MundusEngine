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

`coarse_visual_retention` enables opt-in receipts for an authenticated cooked visual forest catalogue. Use `local` for the ordinary view-driven acquisition, `wider` to acquire dormant 1024 m products in a heading-independent radius, or `worldspace` to acquire the mounted world's catalogued 1024 m layer under the shared memory budget. The same renderer still selects which cuts to draw. Compare the three modes at the same pose and pressure settings. [Coarse geometry ownership and receipts](../crates/mundus-viewer/src/forest_tier_startup/README.md)

## Optional builds

- `tracy` adds on-demand loopback tracing. Pass `--tracy` or set `profiling.tracy` and connect a matching Tracy capture client.
- `allocator-mimalloc` selects the alternative viewer allocator at build time.
- `dlaa` enables NVIDIA NGX. Set `dlaa` to true in the viewer file. On Windows the build needs the DLSS and Vulkan headers, `DLSS_SDK`, `VULKAN_SDK` and libclang. Put the release `nvngx_dlss.dll` beside the binary. The `rtgi-reference` example also needs `nvngx_dlssd.dll` beside its executable. [Pinned integration instructions](https://github.com/bevyengine/dlss_wgpu/tree/abcb93452dc548a6f0061e106d1f058511bb02b6#downloading-the-dlss-sdk)

Use `cargo run --locked -p mundus-viewer -- --help` for route, capture and launch options. [Viewer source map](../crates/mundus-viewer/src/README.md)
