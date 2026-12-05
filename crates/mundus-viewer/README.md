# mundus-viewer

The native Bevy application for walking a world, editing an authoring baseline,
and capturing repeatable runtime diagnostics. All three entry points use the
same application and world streaming systems. See the [workspace launch
commands](../../README.md) and run `cargo run --locked -p mundus-viewer -- --help`
for mode-specific flags.

- [Application and subsystem map](src/README.md)
- [Standalone graphics fixtures](examples/README.md)
- [Binary and shader integration tests](tests/README.md)

`Cargo.toml` pins Bevy and the local graphics extensions. Optional build features
provide Tracy instrumentation (`tracy`), the allocator comparison
(`allocator-mimalloc`), and NVIDIA DLAA (`dlaa`). `rtgi-reference` also
builds Solari support for the native reference example. It implies `dlaa`.

## GPU headless

Use `--headless` with the ordinary Game or Editor when a route, screenshot
or pixel pick needs the GPU. Mundus renders the final main view, including
the Editor UI, into an image with the physical size from `--resolution`.
Installed paths are relative to GameRoot. Set `WGPU_BACKEND=vulkan` for the
Vulkan verification profiles.

```powershell
$env:WGPU_BACKEND = 'vulkan'
& "$gameRoot/Game.exe" --headless --resolution 960x600 --capture-spawn Screenshots/headless/game.png
cargo run --locked --release -p mundus-viewer -- --headless --loose data/portal-lab --editor local-data/headless-edits --terrain-edit-route artifacts/headless-terrain
```

With a PNG `--capture-spawn` in headless Editor, repeat `--pick-pixel X,Y`
for zero-based physical viewport coordinates. Each request uses the settled
capture camera and produces a `VIEWPORT_PICK_RECEIPT` in request order.
See the [verification tools](../../tools/README.md) for a bounded launch
with logs and a passive Windows desktop audit. Physical Alt-click and
display-present measurements use the ordinary windowed launch.

For a CPU-only check of the Game placement lookup, pass
`--pack PACK --lookup-placement SPACE/ID`. Repeat the lookup flag to query
several IDs in the same snapshot. The command prints one JSON record per
query without loading the room or initializing rendering. Rooms need the
private authority prepared by Game startup. The
[lookup contract](src/stream/README.md) describes the runtime ticket and budgets.
