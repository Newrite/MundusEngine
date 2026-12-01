# Profiling guide

Use profiling to answer a concrete engineering question and guide implementation, not merely to produce an acceptance report. Follow [performance measurement](performance.md) for comparison rules, [benchmark workloads](benchmarks.md) for reproducible routes, and [project requirements](requirements.md) for acceptance targets. The tools complement one another; choose the smallest set that can establish the cause and the result.

## Choose the right instrument

| Question | Preferred evidence |
| --- | --- |
| Is gameplay actually smoother? Are frames missed or delayed? | PresentMon, ordinary release, matched movement and display intervals. |
| Which CPU work or wait delays the frame? Why does a turn hitch? | Tracy, native game/render boundaries, and targeted counters or sampling where necessary. |
| Which GPU pass or submission is expensive? | Native GPU timestamps and pass telemetry; a GPU profiler when finer attribution is needed. |
| Why are visible assets late despite good FPS? | Native readiness and residency events, Tracy across dispatch and worker stages, and a matched camera route. |
| Is memory pressure, allocation or resource churn responsible? | Managed residency and native memory observations, allocation/retirement counters, and targeted CPU profiling. |

For substantial rendering, streaming or frame-time changes, measure the ordinary release first, investigate the limiting stages, then compare ordinary releases after the change. Use instrumented runs for attribution, not as a substitute for the normal user-visible workload. Do not infer a CPU or GPU bottleneck from FPS or utilization alone.

## PresentMon: frame pacing on Windows

Use the console capture tool from the [PresentMon releases](https://github.com/GameTechDev/PresentMon/releases). The local [PresentMon documentation](../materials/profiling/PresentMon/README-ConsoleApplication.md), when available in the primary checkout, and the [upstream console guide](https://github.com/GameTechDev/PresentMon/blob/main/README-ConsoleApplication.md) explain the CLI and version-specific columns. Locate the installed executable and check its `--help` before capturing.

Build the ordinary release with the same production features required by the selected workload; do not enable Tracy or expensive diagnostic readbacks for the display comparison. Example commands from the workspace root (adapt the pack and preset to the workload):

```powershell
cargo build --locked --release -p mundus-viewer
# Terminal 1: create a fresh output directory and start the timed capture.
$presentMon = 'PATH_TO_INSTALLED_PRESENTMON_CONSOLE_EXE'
New-Item -ItemType Directory -Path artifacts/profile-run
& $presentMon --process_name mundus-viewer.exe --output_file artifacts/profile-run/presentmon.csv --timed 60 --terminate_after_timed --no_console_stats
# Terminal 2: run the representative viewer workload during the capture window.
& .\target\release\mundus-viewer.exe --pack local-data/portal-lab --config config/viewer.json
```

Use a suitable capture duration for the route rather than the example's fixed duration. Start capture before launching for startup tests; for warm traversal, start after the intended warm-up and include the whole measured route. Keep the viewer in the intended foreground state. Use `--process_id` instead if the process is already running or more than one viewer can match the name. Do not combine unrelated processes, swapchains, present modes or refresh states. Check that ETW capture is working and rows belong to the intended viewer and primary swapchain.

For a viewer that the capture tool should start, use [the PresentMon 2.6.0 capture tool](../tools/presentmon_capture.py) with `launch`. It starts PresentMon first, waits for the named ETW session to exist, then launches the viewer and verifies display intervals for the PID it started. Capturing a viewer that is already running by PID also works for a local same-user process; the PresentMon-first order is what lets the capture select the process by name and stop with its exit.

```powershell
python -B tools/presentmon_capture.py launch $presentMon artifacts/profile-run --seconds 25 -- `
  .\target\release\mundus-viewer.exe --pack $pack --config $config
python -B tools/presentmon_capture.py capture $presentMon artifacts/profile-pid $viewerPid --seconds 10
```

The tool records its exact command and cleans up its own named session if PresentMon is interrupted or exits with an error. On a viewer timeout, launch mode terminates the child it started. `verify OUTPUT [PID]` checks an existing v1-metrics capture. PresentMon writes its console log as UTF-16, so read it with a decoder for that encoding; its readiness messages are block-buffered into a redirected file, so the tool waits on the named session instead. If a capture produced no rows, look for an orphaned session from an interrupted run with `logman query -ets` and stop it by its exact recorded name once its collector has exited; a direct Kernel-Process provider enable needs elevation and can leave an empty session behind when it fails. Elevation is otherwise needed only to query short-lived processes or processes owned by another user.

Read the CSV using the installed tool's metric schema. Distinguish application/present cadence (`FrameTime` or `MsBetweenPresents`, depending on schema) from displayed cadence (`DisplayedTime` or `MsBetweenDisplayChange`). Keep nondisplayed/dropped frames and unavailable observations visible in the analysis; do not silently exclude them or treat missing values as zero. Do not enable `--exclude_dropped` for the ordinary capture. Report valid counts, p50/p95/p99, maximum and deadline misses. PresentMon observes presentation/display events; it does not identify the cost of an individual engine system or directly measure physical panel response. A fast GPU duration or a frequent Present call is not proof of smooth display pacing.

## Tracy: CPU critical paths and task latency

The viewer's Cargo feature `tracy` enables Bevy's Tracy layer with the on-demand loopback client. Enable it at runtime with `--tracy` or `profiling.tracy: true`. See [viewer configuration](../config/README.md) and the [Bevy profiling guide](https://github.com/bevyengine/bevy/blob/v0.20.1/docs/profiling.md).

Use a capture/GUI/CSV exporter version compatible with the Tracy native client resolved in `Cargo.lock`. Determine it from the resolved `tracy-client-sys` package and its bundled Tracy version, not the version number of the Rust wrapper. Obtain the matching tools from the [Tracy releases](https://github.com/wolfpld/tracy/releases) or build that release's tools. Check the executable names and flags locally. Example with `tracy-capture` and `tracy-csvexport` on PATH:

```powershell
cargo build --locked --release -p mundus-viewer --features tracy
# Terminal 1: use a fresh path and start the collector before the viewer.
New-Item -ItemType Directory -Path artifacts/tracy-run
tracy-capture -a 127.0.0.1 -o artifacts/tracy-run/capture.tracy -s 30
# Terminal 2: launch the same workload with the additional Tracy feature/flag.
& .\target\release\mundus-viewer.exe --pack local-data/portal-lab --config config/viewer.json --tracy
# After the capture finishes, export relevant zones for offline analysis.
tracy-csvexport -f streaming. artifacts/tracy-run/capture.tracy > artifacts/tracy-run/streaming.csv
```

Preserve all other production build features, such as `dlaa` when the workload uses it. Keep ordinary and profiled executables separate for comparisons or rebuild the correct variant before each arm. Open the `.tracy` file in the compatible Tracy GUI for the thread timeline, zone nesting, scheduling and individual slow frames. For automated analysis, check the exporter's available aggregate and per-occurrence modes; aggregated zone statistics alone cannot establish per-frame critical-path cost. Choose filters based on the actual source and capture, and confirm the intended zones and time window are present.

Inspect the game thread, render thread, workers, and the synchronization between them. In the pipelined renderer, `wait_for_render_world` includes main-thread tasks pumped while awaiting the prior render world. `extract_render_world` covers the subsequent handoff. Begin with the expensive frame or delayed event, then follow its causal chain. A long zone may include waiting, not CPU execution. Separate busy work from elapsed latency, blocking and queue waits; use stack samples or context-switch observations when available and necessary. Do not sum nested spans or overlapping worker durations into frame time. A fast main thread can still be delayed by a prior render frame, deferred commands, or contention from background workers.

Add targeted instrumentation only when existing spans and observations cannot distinguish plausible causes. Avoid per-object logging, excessive tracing, captures or readbacks in performance-sensitive loops. If profiling changes the workload materially, use the trace for diagnosis and confirm the benefit in the ordinary release.

## Packed-file I/O on Windows

Use the startup QPC anchor and stage receipts to bracket private pack validation. On a host with kernel profiling rights, collect FileIO and DiskIO together to relate file opens and logical reads to device traffic. Process I/O byte counts and VFS payload bytes include cached reads. Without kernel tracing, record cumulative read bytes for the physical disk holding the packs and sample background traffic before and after the run. The disk delta includes other processes. Classify runs by observed traffic and record preparation and cache state. For warmed range comparisons, use the existing VFS probes. [VFS probes](../crates/mundus-vfs/examples/README.md)

## Native frame and GPU timing

Use a copy of the selected viewer configuration with `profiling.gpu_frame_timing` enabled for the terrain-flight workload in [benchmarks.md](benchmarks.md). Inspect the native timeline and pass receipts to separate game CPU, render CPU, GPU graph execution and presentation. For example, validate the generated sidecars:

```powershell
python -B tools/verify_frame_timeline.py artifacts/terrain-flight
```

Use the one-based `flight_row` and actual submission identity for native joins. Align external captures by verified timestamps, frame markers or matched route windows; do not assume a Tracy frame number or a PresentMon row equals the engine route row. CPU and GPU clocks have different timebases. Treat unobserved stages, unsupported timestamps, writer drops and incomplete submissions explicitly. [Timing source map](../crates/mundus-viewer/src/render/gpu_frame_timing/README.md) · [Diagnostic tools](../tools/README.md)

Set `MUNDUS_VK_ACQUIRE_TRACE=1` with `wgpu_hal::vulkan::swapchain::native=info` in `RUST_LOG`, then reduce the trace with `python -B tools/summarize_vulkan_acquire.py <viewer.log> --output <summary.json>`. The three timeout stages are `previous_submission_timeout`, `acquire_timeout` from `vkAcquireNextImageKHR`, and `fence_timeout` after Vulkan has acquired the image. `vk_result_counts` counts Vulkan results recorded in the trace. A non-timeout error from the previous-submission wait can return before the HAL emits a row, so the reducer can omit those failures. A successful `fence_ns` sample measures presentation pacing. [Vendor contract](../vendor/README.md#wgpu-hal-3002)

Set `RUST_LOG=warn,bevy_core_pipeline::render_submission=debug` in a separate native attribution run to record command buffer count and wall times for encoder finish and queue submit. Encoder finish includes wgpu command replay, pass validation, resource tracking and backend command recording. Compare these spans with the render preparation interval and GPU execution before attributing a frame stall to any one stage.
Add `bevy_render::renderer::encoder_finish=debug` to identify individual encoders that take at least 5 ms. These encoders can finish concurrently. Use the graph's finish span for elapsed CPU latency. Join submission timing to camera cut and hold markers, then sample the slow encoder threads during the affected frames. Within bindless passes, descriptor array width, number of distinct resources, and frequency of rebinds are separate sources of CPU work.

For direct directional shadow passes, `bevy_pbr::render::shadow_tile_overlay::directional_stock_runs=debug` reports physical draws and pipeline sets on the ordinary grouped path. Pair the counts with the encoder finish intervals when comparing compact caster variants.

Add `bevy_pbr::directional_gpu_scene=debug` to measure directional
argument preparation, cached ranges and argument backing per physical cascade.
Join those ranges to the pass census and GPU timestamps. A counted multidraw
call is one API command and can issue multiple indexed arguments. Use
`MUNDUS_STATIC_GPU_SCENE=direct` for the pooled-direct control and compare the
complete render interval, including preparation, encoder finish and queue
submission. Use `MUNDUS_STATIC_GPU_SCENE=split-encoders` to compare separate native
cascade encoders with the default ordered encoder.

For placement and early G-buffer attribution, add
`mundus_viewer::stream::demand_work=debug,mundus_viewer::stream::binding_work=debug,bevy_core_pipeline::gbuffer_work=debug`
to the diagnostic run. These counters report demand invalidations, visited
draw sets and groups, changed bindings, direct draws, and GPU state changes.
Compare them with the corresponding game Update, G-buffer recording and
encoder-finish zones. Keep these counters off in routine pacing comparisons.
The static GPU scene reports candidate groups and instances, model slabs,
multidraw calls, scratch bytes, and the jobs written to GPU storage. The
G-buffer census counts each multidraw API call once. Its direct index
references cover the direct fallback draws. Use the static scene compute span
and the asynchronous `static GPU scene emitted` samples for indirect command,
instance and index-reference counts.

## Asset streaming and readiness

For slow appearance of geometry or textures, measure both frame pacing and request-to-usable/target-ready latency. Use ordinary game/editor execution with representative movement, camera turns, stops and revisits. Separate cold startup from warm traversal and verify the requested and actually available LOD/mip coverage. When investigating startup, `profiling.startup_coverage` can measure readiness of the held initial view; it deliberately changes the initial motion and includes diagnostic work, so do not confuse that control with ordinary time to movement or physical display.

Follow the relevant resource and generation through demand detection, admission/queue waiting, VFS reads, decode/preparation, deferred application, GPU upload/confirmation, and publication of the current draw/material. Distinguish first usable coarse coverage from requested detail. Separate time spent executing a stage from time waiting to enter it. Check cancelled and obsolete work, queue depth/age, byte counts, throughput, resource reuse, pressure and safe retirement. Identify whether latency comes from demand detection, dispatch, I/O, preparation, frame budgets, synchronization, GPU work or another dependency before changing priorities or budgets.

Mesh and texture `request` rows begin at admitted dispatch. Their `gpu_ready` rows acknowledge prepared render assets and validated backing during extraction. Queue completion separately controls upload and retirement charges. Correlate first prepared bindings or physical draw evidence separately. The render-graph GPU timestamp brackets graph work. wgpu can prepend queue-write copies to a later submission, and completion callback registration can submit pending writes before the graph. Use native queue observations for those copies and submissions.

For churn, track mesh binding replacements by room root and draw identity across camera cuts and traversal. Separate first bindings, tier changes, and same-tier handle changes. Count texture VFS bytes and prepared tail uploads separately from cached tail activation and material writes. Join replacement bursts to the corresponding game and render timing stages and verify the same route endpoints and coverage in both runs.

An optimization must not merely shift a stall to another frame or keep FPS high by delaying required content indefinitely. Validate coverage, visual quality, latency and end-to-end performance together. [Streaming source map](../crates/mundus-viewer/src/stream/README.md) · [Residency](residency.md)

Keep raw traces, CSV files and temporary reductions under ignored output directories. Report the findings and limitations for the current task in the conversation; do not accumulate past captures or benchmark results in permanent documentation.
