# Viewer allocator experiment plan

## Mechanism

Compare the viewer's default Rust allocator with opt-in mimalloc. Rust's
`System` uses the Windows heap APIs. The Rust reference permits one global
allocator in the executable and its recursive dependencies. Declare it in
the viewer binary. The default build, cooker, libraries, native C runtime
and renderer budgets retain their existing allocator and resource policies.
[Rust System](https://doc.rust-lang.org/std/alloc/struct.System.html) ·
[Rust global allocator contract](https://doc.rust-lang.org/reference/runtime.html#the-global_allocator-attribute)

Mimalloc shards free lists by page and batches cross-thread frees (paper §2.4). Mundus
decodes assets on workers and moves ownership to the main and render threads.
Unreal lists mimalloc among its platform allocator choices. Flax's Windows
implementation adds profiler hooks to aligned CRT allocation, and Godot
4.4 adds accounting around CRT allocation. These are precedents for testing
allocator policies. Measure their applicability to Mundus on its own scene.
[Microsoft Research paper](https://www.microsoft.com/en-us/research/publication/mimalloc-free-list-sharding-in-action/) ·
[Unreal allocator choices](https://dev.epicgames.com/documentation/unreal-engine/API/Runtime/Core/FGenericPlatformMemory/EMemoryAllocatorToUse?application_version=5.8) ·
[Flax Windows implementation](https://github.com/FlaxEngine/FlaxEngine/blob/533d9332f34a98f1e858203cfca390ac94538c45/Source/Engine/Platform/Win32/Win32Platform.cpp#L263-L280) ·
[Godot 4.4 memory implementation](https://github.com/godotengine/godot/blob/4.4-stable/core/os/memory.cpp#L99-L201)

Use optional `mimalloc` 0.1.52 with default features disabled. Its locked
`libmimalloc-sys` 0.1.49 builds mimalloc 3.3.2 as a static library and uses
C++17 on x64 Windows MSVC. The Rust wrapper calls the `mi_*` functions.
Leave CRT interposition and allocation-event tracing off for timed runs.
Earlier Mundus heap evidence measured a diagnostic wrapper around `System`.
[Wrapper source](https://docs.rs/crate/mimalloc/0.1.52/source/src/lib.rs) ·
[Native build flags](https://docs.rs/crate/libmimalloc-sys/0.1.49/source/build.rs) ·
[Native version](https://docs.rs/crate/libmimalloc-sys/0.1.49/source/c_src/mimalloc/v3/include/mimalloc.h) ·
[Existing heap evidence](ROUTE_HEAP_EVIDENCE.md)

The viewer's `tracy` feature selects Bevy's CPU zone tracing and the
existing GPU timing remains available. Bevy 0.20.1 uses a separate
`trace_tracy_memory` feature to declare `ProfiledAllocator<System>`. That
would conflict with the viewer's allocator. A future heap-event experiment
would need a single declaration that wraps the selected backend.
[Bevy features](https://docs.rs/crate/bevy/0.20.1/source/Cargo.toml.orig) ·
[Bevy global allocator declaration](https://docs.rs/crate/bevy_log/0.20.1/source/src/lib.rs)

## Implementation and verification

1. Add `allocator-mimalloc = ["dep:mimalloc"]` and the optional binding to
   `crates/mundus-viewer/Cargo.toml`. Refresh `Cargo.lock` while retaining
   unrelated resolutions. Add the feature-gated `#[global_allocator]`
   declaration in `crates/mundus-viewer/src/main.rs`.
2. Run `cargo tree --locked --offline -p mundus-viewer -e features
   --target x86_64-pc-windows-msvc` in four states: default, mimalloc, Tracy,
   and mimalloc plus Tracy. Expect mimalloc and its native dependency only in
   the selected states, with CRT override and Bevy memory tracing absent.
   Run `cargo fmt -p mundus-viewer -- --check` and the existing viewer `config_cli`
   tests, which exercise the executable before it opens a window.
3. Build and link all four configurations from the same revision, lockfile,
   toolchain, and target directory. Run the two ordinary release executables
   on the timed route. Run each executable with `--help` and
   `MIMALLOC_SHOW_STATS=1` in a diagnostic process to witness mimalloc
   initialization and exit in the two enabled builds. Remove the setting
   from the timed environment.

```powershell
# Run from the allocator branch in PowerShell 7.
$bins = 'F:/MundusEngine/artifacts/coastal-highlands/allocator-abba/bin'
New-Item -ItemType Directory -Path $bins -ErrorAction Stop | Out-Null
$arms = [ordered]@{
    system = @()
    mimalloc = @('--features', 'allocator-mimalloc')
    'system-tracy' = @('--features', 'tracy')
    'mimalloc-tracy' = @('--features', 'allocator-mimalloc,tracy')
}
# Use the same absolute target directory for each native build.
$target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path (Get-Location) 'target' }
foreach ($name in $arms.Keys) {
    $features = $arms[$name]
    cargo build --locked --offline --release --target-dir $target -p mundus-viewer --bin mundus-viewer @features
    if ($LASTEXITCODE) { throw "Viewer build failed ($name)" }
    New-Item -ItemType Directory -Path "$bins/$name" -ErrorAction Stop | Out-Null
    Copy-Item -LiteralPath "$target/release/mundus-viewer.exe" -Destination "$bins/$name/"
    Get-FileHash -LiteralPath "$bins/$name/mundus-viewer.exe"
}
```

## Native comparisons

Use the reserved native measurement slot. Run both ordinary binaries at
3440×1440 using Vulkan and the archived `auto_vsync` preset on the same 120 Hz
display. Use `local-data/coastal-highlands/pack-continental-grounded` and
`artifacts/coastal-highlands/upstream-renderer-baseline/4e522a6/flight-config.json`.
The SHA-256 of the pack's `active.idx` is
`9151a1d5dd52b5e019ac573da4a478eb3d32cffce6c82f56956a8172d97f7784`.
The preset SHA-256 is
`7aab4acf59db8df9a1df7bc0a62fb757a993fae1bf4a303a609bbef6dce2bb67`.
Record the full pack manifest, viewer and capture tool digests, compiler,
driver, power settings, cache state, and effective environment. Match all
budgets, renderer settings, foreground focus and swapchain mode. Use the
same preload before each warm run. Label cold startup separately if the
cache can be controlled.

Run one 19.584 km sweep lap per launch at 150 m/s outbound using the archived
return speed, pitch −4°, altitude 250 m, and rise 180 m. Measure two warm
pairs in A/B/B/A order with a fresh process each time. Preserve separate
startup, accepted flight, and turnaround windows. For a CPU-sensitive
check, repeat with a preset copy that changes only resolution to 960×600.
Extend with a reverse-order block when the apparent effect is within repeat
variability. For retention, run the same route for six laps per allocator
and compare matched positions on the final three laps. Keep the cache and
sampling controls consistent. The 3440×1440 run supplies the main FPS evidence.
[Coastal Highlands route](COASTAL_HIGHLANDS.md) ·
[Native frame pacing controls](FRAME_PACING_EVIDENCE.md)

```powershell
# After freezing the binaries, set $commit, $arm (system or mimalloc), and a fresh $case.
$root = 'F:/MundusEngine'
$reference = "$root/artifacts/coastal-highlands/upstream-renderer-baseline/4e522a6"
$out = "$root/artifacts/coastal-highlands/allocator-abba"
$trial = @{
    Mount = "$root/local-data/coastal-highlands/pack-continental-grounded"
    Backend = 'pack'
    SourceCommit = $commit
    Config = "$reference/flight-config.json"
    Pitch = -4; Altitude = 250; SweepRise = 180
    Profile = 'sweep'; Speed = 150; Laps = 1
    Evidence = "$out/$case"
    Viewer = "$out/bin/$arm/mundus-viewer.exe"
    PresentMon = "$root/artifacts/terrain-flight-preflight/PresentMon-2.6.0-x64.exe"
    TimeoutSeconds = 260
}
$env:WGPU_BACKEND = 'vulkan'
& "$reference/measure-route.ps1" @trial
```

Require successful exit, completed route, and comparable coverage and
residency. Join App, Game, Render and GPU samples by frame ID and PresentMon
samples by PID and QPC. Report first frame, coarse and full GPU coverage
latencies, matched pose windows, stalls and holds, App/Game/Render/GPU
p50/p95/p99, PresentMon inter-display p50/p95/p99 and missed refresh
intervals. Report peak working set, sampled private bytes, tail working set
and private bytes, and sampled WDDM dedicated/shared memory at matched
poses. Compare retention after traversal and report missing counter samples.
Keep startup, hold, and movement statistics distinct. Compare per-run and
paired measurements with each arm's observed spread. Reuse the archived
route reducer and the viewer frame-timeline verifier.

Additional RAM or VRAM is acceptable when the frame-time gain exceeds
observed run-to-run variation and holds across repeat pairs. Attribute a
VRAM delta only at comparable scene coverage and residency. Lower
Game/Render timings under a stable refresh cap measure CPU headroom.
Claim an FPS change only from presentation evidence or an additional
matched uncapped comparison.

## Verification before native runs

On Rust 1.100.0 for x64 Windows MSVC, the feature graph passed in all
four states. The allocator dependencies appeared only in the two selected
viewer states. Bevy's `trace_tracy` appeared only in the two Tracy states.
Allocator override and `trace_tracy_memory` were absent throughout, and
the cooker graph contained no mimalloc dependency. Viewer formatting and
the Git whitespace check passed. On `89a6dfd`, all three measured release
binaries linked and passed the CLI smoke. A release check also passed
with both mimalloc and Tracy enabled.

## Native result on the exterior sweep

System and mimalloc each completed two 19.584 km flights on the same
3440×1440 Vulkan pack. Their PresentMon display p50/p95/p99 was about
41.66/75.00/91.66 ms in all four runs. Balanced common foreground bins
put mimalloc's paired median Game delta at +0.026 ms and App at
−0.953 ms. One System run was foreground in 89 of 135 process samples.
The balanced calculation used only shared complete foreground position
bins. The raw PresentMon quantiles cover each process's full lap.

System peak working set was 1378.6/1377.8 MiB and sampled private
bytes were 2233.8/2234.9 MiB. Mimalloc measured 1578.8/1612.4 MiB
and 2672.0/2676.5 MiB respectively. Dedicated WDDM high water was about
935.7 MiB in all runs. Full startup readback was 7.335/7.310 s with
System and 7.127/7.076 s with mimalloc. Keep System for the measured
viewer profile. The extra resident memory bought a small startup
improvement and no detectable gain in presentation quantiles. The
optional feature is available for a future CPU-bound profile. The
secondary 960×600 profile was outside this comparison.
[Paired measurements](../../../artifacts/coastal-highlands/performance-ab/89a6dfd5e48ce52c1feb57753a7c2a82e3a56a98/balanced-A-B/summary.json)
