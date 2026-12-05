# Benchmark workloads

Run from the repository root. Use a fresh output directory per run. Rebuild derived world data with the pinned toolchain when its format changes. These original corpora exercise selected production paths for development and regression checks. Milestone workloads and acceptance targets are specified in the [project requirements](requirements.md). Use the [measurement procedure](performance.md) when comparing runs. GPU captures use headless. Use an explicit windowed session for display timing, PresentMon, focus checks, physical Alt-click and F10. Keep the viewer focused for display timing. Bevy requests 60 Hz updates when the viewer loses focus, regardless of the display refresh rate.

## Portal Lab

The checked-in authoring mount exercises two bidirectional spaces, PBR, resident texture swaps, terrain editing and user-layer persistence.
The [native Editor picking controls](../tools/README.md#native-editor-picking) add a known packed overlap, a masked LOD and real edit, undo and portal re-entry gestures.

```powershell
cargo run --locked --release -p mundus-cook -- data/portal-lab local-data/portal-lab
cargo run --locked --release -p mundus-viewer -- --headless --pack local-data/portal-lab --route artifacts/portal-route --load-delay-ms 60
cargo run --locked --release -p mundus-viewer -- --headless --loose data/portal-lab --editor local-data/portal-edits --terrain-edit-route artifacts/portal-edit
cargo run --locked --release -p mundus-cook -- data/portal-lab local-data/portal-lab local-data/portal-edits
```

Use the Portal Lab verifier for the texture, geometry, environment or terrain evidence collected. The delay argument injects late readiness into the portal control. Include it in matched comparisons only when the comparison calls for an injected delay. [Capture tools](../tools/README.md) · [Viewer](../crates/mundus-viewer/README.md)

## Exterior stress

Use the generator to vary placement and texture counts. Compare `--placements 5000` and `--placements 200000` with the same seed and options. To include skinned placements, pass `--skinned-placements` with `--skinned-mesh` pointing to a converted mesh product. Give each arm its own fresh directories.

```powershell
$scene = 'local-data/exterior-200k'
cargo run --locked --release -p mundus-world --example streaming_stress_corpus -- $scene --placements 200000 --alpha-mixed
cargo run --locked --release -p mundus-cook -- --placement-pages "$scene/source" "$scene/pack"
cargo run --locked --release -p mundus-viewer -- --headless --pack "$scene/pack" --config config/viewer-exterior-stress.json --terrain-flight-route "$scene/flight" --flight-pitch 0 --flight-laps 3 --resolution 3440x1440
```

For a packed versus cooked-loose comparison, cook the same source with the same placement paging mode. Pass `--loose` to the cooker for the loose output and mount it with the viewer's `--loose` option. Verify the mounted products independently and give each route a fresh output directory.

## Coastal Highlands

Coastal Highlands uses forest, grass, ridges and sea to expose the rendering and residency costs of long views. Use the checked-in [Continental profile](../config/viewer-coastal-continental.json) for the runtime settings and forest policy. Use a local Blender executable via its path or `PATH`.
Record `forest_lod_settings.json` with the launch. Hold the resolved
regional canopy, spatial forest and individual mesh bands equal when
comparing an optimization within the same quality profile.

```powershell
cargo build --locked --release -p mundus-cook --bin mundus-cook --example coastal_streaming_corpus
cargo build --locked --release -p mundus-world --example coastal_highlands --example placement_page_probe
cargo build --locked --release -p mundus-viewer
$scene = 'local-data/coastal'
$bin = 'target/release'
blender --background --factory-startup --disable-autoexec --threads 1 --python-exit-code 5 --python tools/build_coastal_highlands_assets.py -- "$scene/dcc"
& "$bin/examples/coastal_highlands.exe" --assets "$scene/dcc" --cooker "$bin/mundus-cook.exe" --output "$scene/authoring"
& "$bin/mundus-cook.exe" --placement-pages "$scene/authoring" "$scene/pack"
& "$bin/examples/placement_page_probe.exe" packed "$scene/pack" verify
```

The Expanded generator adds seeded meshes, textures and placements to an existing authoring mount. Its `--help` lists the default scale and available overrides. The validator checks digests, LOD and mip layouts, and placement references through packed VFS. Record `generation.json` and the catalog digest with the run.

```powershell
$expanded = 'local-data/coastal-expanded'
& "$bin/examples/coastal_streaming_corpus.exe" generate "$scene/authoring" $expanded --jobs 3
& "$bin/mundus-cook.exe" --placement-pages --authoring-provenance "$expanded/authoring" "$expanded/pack"
& "$bin/examples/coastal_streaming_corpus.exe" verify "$expanded/authoring" "$expanded/pack"
```

The `straight` route follows the terrain axis. The `sweep` variant varies heading, pitch and altitude. Both start on the first update and traverse at the requested real-time speed. `snap-turn` alternates views at the eastern endpoint and begins each observation interval as soon as the camera applies the turn. Use the same routes for both worlds in the game and editor. These commands run a game sweep and an Expanded editor snap-turn with GPU image output.

```powershell
$config = 'config/viewer-coastal-continental.json'
& "$bin/mundus-viewer.exe" --headless --pack "$scene/pack" --config $config --terrain-flight-route "$scene/sweep" --flight-profile sweep --flight-laps 3 --flight-speed 150 --flight-pitch -4 --flight-altitude 250 --flight-sweep-rise 180
& "$bin/mundus-viewer.exe" --headless --loose "$expanded/authoring" --config $config --editor "$expanded/edits" --hlod-editor-base "$expanded/pack" --hlod-cache "$expanded/hlod-cache" --terrain-flight-route "$expanded/editor-snap-turn" --flight-profile snap-turn --flight-altitude 250 --flight-pitch -4
```

Use a separate launch for the `profiling.startup_coverage` control. It holds the initial pose, records prepared geometry coverage and first base-color binding coverage at any resident mip, then confirms requested mesh and texture detail and captures the result. `profiling.gpu_frame_timing` records submission-correlated GPU and CPU sidecars during any flight. Validate those sidecars with `python -B tools/verify_frame_timeline.py <route>`.

For time to first loaded display and first camera movement, explicitly run windowed packed Game
with `--flight-profile startup-turn`. It applies the first turn when the
ordinary primary-window handoff is acknowledged. Capture from before process
launch, and keep the startup render proof, the native display events, and the
applied pose timing. Use the same prepared products for each launch.

```powershell
& "$bin/mundus-viewer.exe" --pack "$scene/pack" --config $config --terrain-flight-route artifacts/coastal-startup-turn --flight-profile startup-turn --flight-altitude 250 --resolution 3440x1440
```

[Startup turn and focus records](../crates/mundus-viewer/src/route/terrain_flight/README.md)

Keep `window_focus.csv` with windowed flight timing captures. Its initial sample and subsequent changes record engine focus and effective Winit pacing alongside the Windows foreground PID. Use the flight clock to align the samples with the measured interval. [Terrain flight traces](../crates/mundus-viewer/src/route/terrain_flight/README.md)

For warm reversal isolation, use repeated snap-turn holds with a fixed sun and
compare the first update after each turn with settled updates at the same
destination pose. Join the placement demand, binding work and submission
diagnostics to the application frame and the confirmed render submission.
Count mesh publication and texture acknowledgements in both samples. Record
actual display intervals with PresentMon and match its QPC clock to the
frame timeline. Compare emitted instance and index counts alongside elapsed
time so a visibility or LOD difference remains visible in the result.
Use `bevy_render::frame_preparation=debug` for the visibility extraction,
render-world handoff and render schedule stage timings. An additional run with
`MUNDUS_STATIC_GPU_SCENE=cpu-visibility` isolates CPU frustum admission while
retaining counted indirect submission and the same placement and LOD policy.
Enable `bevy_light::directional_shadow_candidates=debug` and
`bevy_pbr::directional_work=debug` to attribute cascade visibility, shadow
queueing, forest coverage and argument preparation.
`bevy_render::surface_queue=debug` and `bevy_render::prepass_queue=debug`
report per-view additions, exits, reactivations and fresh classifications.
`MUNDUS_STATIC_SHADOW_QUEUE=stock` repeats stock shadow admission.
The `external` setting retains only model-owned shadow bins.
`MUNDUS_STATIC_COLOR_LOD=projected` restores the heading-dependent footprint
for the main geometry-only color batches.

For a vegetation LOD comparison, keep the Original and Expanded authoring roots fixed across both cooks and verify the packed placement population. Keep the Continental's 100 m and 250 m bands fixed. Capture representative distances and opposing headings, and use a separate moving-sun run to compare caster coverage and update cost. Record routine pacing separately from GPU timing and fragment probes. [Main-view alpha samples](lighting/validation/alpha-mask.md) · [Directional shadow samples](lighting/validation/directional/shadow-mask-fragments.md)

When comparing changes confined to far forest geometry, cook a fresh overlay with `mundus-cook forest-lods <overlay> settings/forest-far-lods.json <base-pack>` and mount it after the base. This reuses the unchanged placement, terrain, and source asset payloads. Prewarm the current compact shadow products against the same ordered pack list in each arm. Record C3 texel pitch with the selected caster work and compare physical draw receipts separately from prepared phase membership. A separate held run with `bevy_pbr::compact_shadow=debug` confirms when each cascade first draws the generated tiers. Game startup can regenerate superseded far geometry into the private cache when the effective donors and policy are available.

For regional canopy comparisons, prewarm the private forest store with `mundus-cook forest-canopy` using the viewer's ordered pack list. The generated Coastal authoring includes the canopy recipe. To test an older world pack, publish `data/coastal-forest-canopy` as an overlay and mount it last. Match moving sweeps, moving-sun snap-turn holds and a separate five-degree receiver capture in both worlds. Use the C3 physical census for draw calls and index references, the GPU view rows for pass time and the submitted encoder timings for CPU cost. [Canopy cook](../crates/mundus-cook/README.md) · [Directional receiver fixtures](lighting/validation/README.md)

## Terrain coverage control

This control exercises travel under a deliberately small GPU budget. The validator checks coverage and duration against the original 1025×1025 corpus layout.

```powershell
cargo run --locked --release -p mundus-world --example terrain_corpus -- local-data/terrain-corpus 1025 1025
cargo run --locked --release -p mundus-cook -- local-data/terrain-corpus/source local-data/terrain-corpus/pack
cargo run --locked --release -p mundus-viewer -- --headless --pack local-data/terrain-corpus/pack --terrain-flight-route artifacts/terrain-flight --flight-coverage-control --resolution 3440x1440 --terrain-gpu-bytes 262144 --flight-laps 3
python -B tools/verify_terrain_flight.py artifacts/terrain-flight --laps 3 --resolution 3440x1440 --gpu-budget 262144 --minimum-seconds 300
```

## Pressure stages

Set `MUNDUS_MEMORY_PRESSURE_SCRIPT` to a stage JSON for an ordinary game or editor run, optionally with terrain flight. Match scene, camera, budgets, stage durations and eligible observations across arms. During a moving route, accepted position changes advance `hold_frames`. Standing profiles count observations of a held pose. `hold_ms` specifies a separate minimum elapsed duration. For flight, join `memory pressure route` log markers to `flight.csv` by one-based row and confirm that both the stages and the route finish. Check the route completion in `flight_events.csv`. For matched stationary game and editor logs, use `verify_adaptive_memory.py pressure` or `host-pressure` with `--route`, `--game` and `--editor`. [Stage schema](../crates/mundus-viewer/src/memory/pressure_route.rs) · [Adaptive-memory verifier](../tools/verify_adaptive_memory.py)
