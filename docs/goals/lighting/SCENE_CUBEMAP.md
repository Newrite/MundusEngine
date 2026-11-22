# Local scene cubemap reflections

The viewer reads a single authored probe site from `world/portal-lab/reflection-probe.json` and optional viewer budgets from `settings/scene-reflections.json`. Both records have version 1. The site supplies its space, center, half extents in meters and interior falloff. The quality record sets face resolution, maximum generation age, memory, frame time and cost coefficients. The example values are provisional. [Authored fixture](../../../data/scene-probe)

The first producer admits a site when the main eye is inside its bounds and the entire room's forward, untextured primitive geometry is resident. It declines paged terrain, placement pages, streamed mesh/texture donors, deferred batches, and atmosphere maps updated in place. Those cases require independent directional residency and a frozen sky generation. For a static map, the capture uses its skybox and environmental lighting. Skybox pipelines and bind groups must be ready. Water and portal apertures are removed from face visibility. Grass is excluded.

Each request owns a fresh RGBA16F six-layer source, one 90-degree camera and an immutable progress token. A face becomes eligible after the full opaque pass has a pipeline for every visible mesh. A texture copy preserves the native depth-tested color of opaque and masked surfaces before the transparent passes. Both lens and pose must match the intended cube face. The copy and native filter have GPU diagnostic scopes. Each face copy completes on the submission queue. The generator runs after all six copies and filters all GGX mips. Its placeholder output stays private. The camera-bound spatial light probe appears after the filter's completion callback. Diffuse GI keeps its existing owner. Stock PBR and water sample the same local specular cubemap, including roughness mips, parallax and edge weight. A retiring receiver releases its claim before the next capture and a queue fence gates the next reservation.

The maximum age measures time since the first face was admitted. A room revision, room/eye identity or portal crossing, source light/material/mesh change, lost coverage or age expiry withdraws the entire local generation. The existing view environment then supplies fallback lighting. Logs record admission, generation, publication age and retirement. The memory envelope includes color, depth, six source faces, filter mip chains, directional shadow texels and a provisional scratch allowance. Admission estimates face raster work from texels and room draw count, and filter work from GGX and diffuse sample counts.

## Native checks

Run from the workspace root. The headless example requires Vulkan and a new output directory. It renders a metal sphere against its blue environment, a near red occluder in front of a green wall on the probe's +X face, the blue fallback after occluder removal, and finally the green wall in the next generation. The check reads the center pixels from the actual receiver in all four frames and exits with failure on a color mismatch. The control exercises full-mip filtering and a glossy sample. A roughness sweep and per-mip numeric readback remain open.

```powershell
cargo run --locked --release -p mundus-viewer --example scene-probe -- artifacts/lighting/reflections/scene-probe-control
cargo test --locked -p mundus-viewer --bin mundus-viewer render::scene_probe::tests
```

The included viewer room exercises normal VFS admission and authoring. Move the red occluder and check for retirement followed by a new generation. Leaving the bounds should remove the published probe.

```powershell
cargo run --locked --release -p mundus-viewer -- --loose data/scene-probe --editor local-data/scene-probe-edits
```

The coefficients and scratch allowance need calibration against native GPU and allocation traces. A six-face capture generates no transmission, animated grass or time-varying sky data. The viewer falls back while a complete replacement generation is being rendered.
