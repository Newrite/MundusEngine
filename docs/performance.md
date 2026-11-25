# Performance measurement

Choose per-change checks for the code path and risk involved. Use a matched release comparison for a performance claim and run the affected behavior through its ordinary production entry point. Record what the check covered and any acceptance work it leaves open. [Development workloads](benchmarks.md) · [World milestone acceptance targets](requirements.md#world-milestone-acceptance)

## Matched comparisons

Record the revision and binary for each arm. Keep the source manifest, mounted pack catalog, route and camera, quality settings, resolution, foreground and refresh state, adapter, backend, driver, other load and cache conditions matched unless they are the tested variable. Match observations by checkpoint or spatial bin and report sample counts, held and moving frames, camera progress, and missing observations. Reverse or alternate arm order when cache drift or contention can bias a result. Collect display pacing with routine instrumentation and profile the same workload separately for attribution.

## Read the measurements

- Record process launch, first visible frame, usable coarse coverage, full required geometry and material coverage, and first movement as separate events. Record application, shader and OS file-cache states independently. Measure full cook and first user preparation separately from startup with a ready cooked world.
- Report app frame intervals, render CPU stages, GPU durations and displayed intervals separately. On Windows, PresentMon can capture displayed intervals. Include p50, p95, p99, maximum and misses against the agreed deadlines. Record focus, shader compilation and swapchain waits when they affect timing. For overlapping CPU zones, use the union of elapsed intervals on the threads being attributed.
- Join flight, frame timeline, GPU pass and upload receipts by their one-based `flight_row`. CPU marks use one monotonic origin. Convert GPU tick differences using the reported device period. Use submission identity to correlate observations across the separate timebases. The GPU graph span measures its bracket on one queue. Presentation, separate readbacks and copies outside that bracket need separate measurements. Check status, submission identity and dropped rows before summarizing samples. [Frame timeline verifier](../tools/verify_frame_timeline.py)
- Report engine admission, allocator growth, sampled device usage and process working set separately. Include replacement peaks, staging, retirements, actual backing detachments and throughput. In a pressure comparison, check valid coverage, degradation and upload recovery at matched views. [Residency](residency.md)

## Compare visual results

Use exact checks where required by the contract, such as stable identity, a matching publication generation or a binding receipt for a named asset. A fixture may also use exact comparisons to isolate a known input and output. Evaluate LODs, proxies and temporal reuse by their intended coverage, appearance and stability during motion and transitions, together with their end-to-end cost. Match view, lighting and quality settings when testing an approximation and include representative native observations of its intended operating range. [Lighting validation](lighting/README.md)
