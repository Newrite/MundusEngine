# Benchmark workloads

Run from the repository root. Use a fresh output directory per run. Rebuild world data with the pinned toolchain when its format changes. Check the [measurement procedure](performance.md) before comparing results.

## Portal Lab

The checked-in authoring mount exercises two bidirectional spaces, PBR, resident texture swaps, terrain editing and user-layer persistence.

```powershell
cargo run --locked --release -p mundus-cook -- data/portal-lab local-data/portal-lab
cargo run --locked --release -p mundus-viewer -- --pack local-data/portal-lab --route artifacts/portal-route --load-delay-ms 60
cargo run --locked --release -p mundus-viewer -- --loose data/portal-lab --editor local-data/portal-edits --terrain-edit-route artifacts/portal-edit
cargo run --locked --release -p mundus-cook -- data/portal-lab local-data/portal-lab local-data/portal-edits
```

Use the Portal Lab verifier corresponding to the texture, geometry, environment or terrain route. See [tools](../tools/) and the [viewer](../crates/mundus-viewer/README.md) for available capture and editor commands.

## Exterior stress

The generator varies placement and texture counts without changing the engine. Compare `--placements 5000` and `--placements 200000` at the same seed. The optional skinned arm takes a converted skin fixture and a specified number of replacements. Use separate destinations for arm and output. Publication and verification for the packed arm use the ordinary world readers.

```powershell
$scene = 'local-data/exterior-200k'
cargo run --locked --release -p mundus-world --example streaming_stress_corpus -- $scene --placements 200000 --alpha-mixed
cargo run --locked --release -p mundus-cook -- --placement-pages "$scene/source" "$scene/pack"
cargo run --locked --release -p mundus-viewer -- --pack "$scene/pack" --config config/viewer-exterior-stress.json --terrain-flight-route "$scene/flight" --flight-pitch 0 --flight-laps 3 --resolution 3440x1440
```

For a packed versus cooked-loose comparison, cook the identical source and give each route a new destination. Use the same placement paging mode and verify the mounted products independently before comparing timings.

## Coastal Highlands

The original Continental scene covers about 80 km² of dry terrain within a 10,240 m square. Its forest, grass, ridges and sea expose the rendering and residency costs of long views. The checked-in [Continental profile](../config/viewer-coastal-continental.json) specifies the runtime preset and the selected forest policy. Use a local Blender executable via its path or `PATH`.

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

The Expanded generator adds bounded, seeded asset pairs and associated placements to an existing authoring mount. Its defaults add 3,072 distinct meshes and 4,608 base, normal and metallic/roughness textures across 12 resolutions. The validator checks digests, LOD and mip layouts, and placement references through packed VFS. Preserve the generated manifest and the catalog digest when a timing uses this workload.

```powershell
$expanded = 'local-data/coastal-expanded'
& "$bin/examples/coastal_streaming_corpus.exe" generate "$scene/authoring" $expanded --jobs 3
& "$bin/mundus-cook.exe" --placement-pages --authoring-provenance "$expanded/authoring" "$expanded/pack"
& "$bin/examples/coastal_streaming_corpus.exe" verify "$expanded/authoring" "$expanded/pack"
```

The `straight` route follows the terrain axis. The `sweep` variant varies heading, pitch and altitude. `snap-turn` holds at the eastern endpoint and alternates views. These commands launch the Original game sweep and the Expanded editor. For a startup comparison, run the same world, view, mode and cache state on each revision and record the same readiness endpoint.

```powershell
$config = 'config/viewer-coastal-continental.json'
& "$bin/mundus-viewer.exe" --pack "$scene/pack" --config $config --terrain-flight-route "$scene/sweep" --flight-profile sweep --flight-laps 3 --flight-speed 150 --flight-pitch -4 --flight-altitude 250 --flight-sweep-rise 180
& "$bin/mundus-viewer.exe" --loose "$expanded/authoring" --config $config --editor "$expanded/edits" --hlod-editor-base "$expanded/pack" --hlod-cache "$expanded/hlod-cache"
```

When enabled in the route profile, `profiling.startup_coverage` holds the initial pose until the required terrain cut, mesh LOD and texture mip are confirmed. It records the coarse and target readbacks separately. `profiling.gpu_frame_timing` records submission-correlated GPU and CPU timing sidecars. `python -B tools/verify_frame_timeline.py <route>` checks timeline joins.

## Terrain coverage control

The smaller original 1025×1025 regression corpus exercises travel under a deliberately small GPU budget. The validator checks coverage and the route's duration using the corpus layout.

```powershell
cargo run --locked --release -p mundus-world --example terrain_corpus -- local-data/terrain-corpus 1025 1025
cargo run --locked --release -p mundus-cook -- local-data/terrain-corpus/source local-data/terrain-corpus/pack
cargo run --locked --release -p mundus-viewer -- --pack local-data/terrain-corpus/pack --terrain-flight-route artifacts/terrain-flight --resolution 3440x1440 --terrain-gpu-bytes 262144 --flight-laps 3
python -B tools/verify_terrain_flight.py artifacts/terrain-flight --laps 3 --resolution 3440x1440 --gpu-budget 262144 --minimum-seconds 300
```

## Pressure stages

Set the process environment variable `MUNDUS_MEMORY_PRESSURE_SCRIPT` to a stage JSON for ordinary game/editor or terrain flight. Match scene, camera, budgets, stage durations and eligible observations across arms. During a moving route, only accepted position changes advance `hold_frames`. Standing profiles count observations of a held pose. `hold_ms` specifies a separate minimum elapsed duration. The run must finish both the route and all stages. In the logs, join the `memory pressure route` stage markers to `flight.csv` by one-based row, then confirm completion in `flight_events.csv`. Use [the adaptive-memory verifier](../tools/verify_adaptive_memory.py) for matched stationary logs.
