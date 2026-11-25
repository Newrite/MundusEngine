# Water reflection fixtures

[water-reflection.rs](water-reflection.rs) runs without a window and requires a Vulkan adapter. Create the output parent and supply a fresh directory for each run. The fixture compares screen-space, planar, and hybrid water against independent readbacks. It exercises clipping, occlusion, roughness, exposure, target changes, stale exports and fallback. Its image thresholds apply to the controlled scenes.

```powershell
cargo test --locked -p mundus-viewer --bin mundus-viewer render::water::tests
cargo test --locked -p mundus-viewer --example water-reflection
cargo run --locked --release -p mundus-viewer --example water-reflection -- artifacts/water-reflection
```

Add one of these controls after the output directory.

| Control | Coverage |
| --- | --- |
| `--history` | Confirms temporal radiance work for a screen-space hit and compares the reflection against an independent view. The [SSR history fixture](ssr-history.rs) isolates depth rejection, camera cuts, and budget fallback. |
| `--shadow-footprint` | Compares stock and restricted mirror cascades using a caster outside the mirror receiver footprint. |
| `--donor-bounds` | Tests receiver bounds, empty caster queues, and fallback for unsupported draw bounds. |
| `--shadow-draw-receipt` | Observes encoded mirror shadow command work. |
| `--shadow-retention` | Checks reuse of mirror shadow depth. |
| `--planar-transition` | Checks mirror ownership and render receipts across view transitions. |

[Viewer reflection configuration and ownership](../src/render/water/README.md) · [Validation helpers](water-reflection/README.md)
