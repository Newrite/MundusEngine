# Grass rebuild allocation experiment

## Decision and scope

The historical Coastal Highlands ground frame contained 21 fields and 2,288 blades. The paired flight mostly measured GPU passes, especially shadows. A viewer heap trace or a successful Rust allocator API smoke test cannot attribute frame time to a dirty grass rebuild. This experiment runs the actual rebuild on the CPU. [Baseline and allocator audit](../goals/tamriel/STATE.md#первый-нативный-бейзлайн-новых-рендереров)

A rewrite builds a temporary GPU-format entry list for every changed field, then extends a second vector that becomes the published table. A field's temporary list dies immediately. Sorted ECS borrows, gathered inputs and plans live for one system invocation. A published `FieldTables` snapshot can be held concurrently by the render world. Image assets, packed image caches, asynchronous streaming jobs and GPU buffers have their own owners. A frame-wide reset would have no reliable completion point for all these readers. [Grass rebuild](../../vendor/bevy_grass/src/fields.rs) · [Viewer field construction](../../crates/mundus-viewer/src/grass.rs)

## Engine evidence

- Flax builds render lists with a paged arena (4 MiB pages), calls `Memory.Free()` when clearing the list, and returns size-class blocks to a renderer pool. Pool disposal frees the underlying allocations later. Logical arena reset and system memory release are separate events. [RenderList.cpp, lines 238–309](https://github.com/FlaxEngine/FlaxEngine/blob/533d9332f34a98f1e858203cfca390ac94538c45/Source/Engine/Renderer/RenderList.cpp#L238-L309) · [Arena construction and clear, lines 587–633](https://github.com/FlaxEngine/FlaxEngine/blob/533d9332f34a98f1e858203cfca390ac94538c45/Source/Engine/Renderer/RenderList.cpp#L587-L633)
- Godot 4.4's Jolt space owns an allocator and passes it to each physics update. Sixteen-byte aligned requests use the reserved stack, then fall back to the heap. Reverse-order release restores the stack top. The space destructor releases the reservation. This scope is backed by Jolt's job dependencies. [Space lifetime and update, lines 97–166](https://github.com/godotengine/godot/blob/4.4-stable/modules/jolt_physics/spaces/jolt_space_3d.cpp#L97-L166) · [Allocator, lines 66–119](https://github.com/godotengine/godot/blob/4.4-stable/modules/jolt_physics/spaces/jolt_temp_allocator.cpp#L66-L119) · [Jolt ordering contract](https://jrouwe.github.io/JoltPhysics/class_temp_allocator.html)
- Bluepoint grouped temporary allocations by how many engine-defined frames they could live, using a shared arena that could grow and shrink. Its PS4 page sizing was specific to that platform. Santa Monica Studio reported that Lua memory spikes forced large reservations for levels with small typical footprints. Both examples motivate measuring retention after a spike. [Peter Dalton, GDC 2019](https://media.gdcvault.com/gdc2019/presentations/dalton-peter-Beyond%20the%20Remake%20of%20Shadow%20of%20the%20Colossus.pdf) · [Samuel Sternklar, GDC 2023](https://media.gdcvault.com/gdc2023/Slides/God%2Bof%2BWar_Sternklar_Samuel%2B2023-03-31%2B07.08.17.pdf)

## Protocol

Compare a fresh per-field vector, a vector reused across fields of one rebuild, a 2 KiB native Rust hybrid allocator with heap fallback, and direct emission of entries. Compare direct emission with both the historical reservation and exact capacity derived from the final accepted plan. The 2 KiB is an inline-byte experiment setting. Every variant retains the existing GPU storage and species contracts. [Allocator implementation](https://docs.rs/stack-allocator/0.3.0/stack_allocator/)

Call Bevy's registered `rebuild` system synchronously on one thread, including sort, gather, planning, caches, output publication and old snapshot release. Dirty both styles and vary density every measured call. Rotate variant order and run 64 warm-ups per variant per size. Use 21 single-entry 32 m fields with shared 8 × 8 mask and height assets, expand to 1,024 fields including full 16-entry species mixes that spill the hybrid buffer, then unload back to the original 21. The counts and assets are fixtures. This tests a dirty style burst, with synthetic assets and shared styles. The viewer constructs field-specific assets and styles and may rewrite just part of a page.

Check the shader-encoded field and chunk bytes, exact height bits, mask words, image identities, slot metadata, feature flags, versions and kept snapshots on membership transitions. Collect uninstrumented p50/p95/p99 elapsed time separately from thread-local allocator counts and peak live heap delta. Inspect published entry capacity immediately on the first small rebuild after unloading and after subsequent updates. Scratch must die before publication on every path. The hybrid uses Rust borrows to enforce this and its test checks the final bump offset. No wall-clock timing is a hard CI threshold.


## Windows results

Rust 1.100.0 MSVC, Bevy 0.20.1, Ryzen 7 5800X3D, optimized grass code (`opt-level=3`, two codegen units) and existing workspace release libraries. Five consecutive uninstrumented processes each alternated the five variants within each phase. Numbers below are medians of the five per-process percentiles in microseconds, measured around the synchronous system call. The OS can preempt this thread. The allocation column is a separate instrumented run. Counts include allocator requests from the whole system call. Heap peaks are maximum live requested-byte deltas from entry on that thread. They exclude stack bytes, allocator-internal retention, other threads and GPU memory.

| Writer | 21 fields p50 / p95 / p99 µs | Calls | 1,024 fields p50 / p95 / p99 µs | Calls | 21 after unload p50 / p95 / p99 µs |
| --- | ---: | ---: | ---: | ---: | ---: |
| Fresh | 10.5 / 15.8 / 19.6 | 41 | 1032.8 / 1180.5 / 1569.2 | 1185 | 10.4 / 10.8 / 17.7 |
| Reused | 9.8 / 15.1 / 18.1 | 21 | 978.8 / 1179.0 / 1532.7 | 163 | 9.6 / 10.0 / 15.6 |
| Hybrid | 9.7 / 12.5 / 17.5 | 20 | 998.7 / 1267.6 / 1510.8 | 286 | 9.8 / 10.0 / 16.7 |
| Direct | 9.5 / 15.4 / 16.9 | 20 | 961.3 / 1151.3 / 1550.7 | 161 | 9.4 / 9.7 / 15.1 |
| Direct, exact reservation | 9.5 / 15.1 / 16.8 | 20 | 961.5 / 1111.7 / 1525.6 | 161 | 9.4 / 9.8 / 15.4 |

During repeated 1,024-field rewrites, fresh and exactly reserved direct output requested 2,441,068 and 1,606,156 total bytes per call respectively. Peak extra live heap was 1,423,276 and 1,418,668 bytes. Much of it belongs to output and other rebuild stages. Direct and hybrid saved the same 21 allocations at the ordinary size. The 125 large species mixes required fallback allocations with the hybrid. Its leading alignment padding could survive a vector drop until scope reset.

Immediately after shrinking back to 21, with the previous snapshot still held, the historical reservation published **834,912 bytes** for **6,048 bytes** of live entries. Exact sizing published **6,048 bytes**. This also reduced the measured peak during that shrinking rebuild from **899,280 to 70,128 bytes**. The old snapshot remained independently owned. At the next small rewrite all variants used the 6,048-byte entry capacity.

Use direct emission into an exactly reserved table in production. It removed one heap call per rewritten field at both sizes, and the new snapshot relinquished excess capacity on the same update that removed the fields. Experiment-only paths retain the 2 KiB allocator and the reusable vector for repeatable comparisons. The small-fixture tail measurements varied between runs. Field-level measurements establish neither a viewer frame-time improvement nor a working-set reduction.

### Reproduction

From the checkout, isolate the Cargo target from viewer builds. The first command compiles a headless CPU test binary and the second enables thread-local heap instrumentation. Set `MUNDUS_GRASS_RAW=1` on the timing run to emit each sample in nanoseconds.

```powershell
$env:CARGO_TARGET_DIR = Join-Path $PWD 'target/grass-rebuild-probe'
cargo test --manifest-path vendor/bevy_grass/Cargo.toml --release -j 2 --lib --features rebuild-probe fields::tests::probe::dirty_rebuild -- --ignored --nocapture --test-threads=1
cargo test --manifest-path vendor/bevy_grass/Cargo.toml --release -j 2 --lib --features probe-count fields::tests::probe::dirty_rebuild -- --ignored --nocapture --test-threads=1
```

The measurements above compiled the fork's Rust test crate against the exact workspace release dependency artifacts in an isolated output directory. Standalone Cargo resolves the fork's development features independently. The viewer workspace graph uses the default direct writer.

### Remaining allocation candidates

The direct writer still made 20 heap requests on 21 dirty fields. The sorted ECS query rows, gathered `Input` values and accepted `Plan` list each allocate at field scale. Their borrows cannot escape the invocation. A missing image, style or baked ground returns before dirty flags are cleared, allowing the next invocation to retry. This is the next shared-scope allocator experiment. Record each list's element size and capacity, then compare separate standard reservations with a single scoped hybrid for all three. Keep ordinary allocation as overflow, exercise pending-asset retry and measure whether alignment and fallback cancel the saved heap calls. For the 1,024-field mixed workload, 125 additional chance lists remain candidates for direct iteration.

The VFS verifier's up-to-64-KiB buffer has one reader owner and can use a standard reusable vector. Terrain cooking should first avoid constructing temporary mesh payloads that it never serializes. Cross-frame jobs, published tables and GPU resources need completion-based ownership. Rust 1.100 smoke tests for `stack-allocator`, `bumpalo`, `bump-scope` and `blink-alloc` established API compatibility. Any broader adoption needs measurements on a specific owner and workload. [Earlier candidate audit](../goals/tamriel/STATE.md#сверка-goal-и-исследование-аллокаторов-на-59a454f)

## Three borrowed lists in one scope

The follow-up on `codex/grass-borrowed-scratch-experiment` (source `4e587e3`) put the sorted query rows, gathered inputs and accepted plans into one 8 KiB hybrid allocator per Bevy system. At 48/208/40 bytes per item respectively, the three lists consume 6,216 bytes for 21 fields. The allocator takes 8,200 bytes including its cursor and stays with the system between calls. The scope resets on success and pending-asset returns. Oversized lists use and free heap blocks through the allocator fallback. All published tables use the exact-capacity direct writer.

The native paired test passed exact output comparison on every size transition. Thirty headless field tests passed, including missing-style retry, storage-limit handling and holding a 64-field snapshot as the live table shrinks to one. For timing, both backends went through the same test-only allocator dispatch. After a separate run with competing builds, five more processes ran on a reserved CPU lane with the renderers and compilers stopped.

| Phase | System p50 / p95 / p99 µs | Scoped p50 / p95 / p99 µs | Heap calls System / scoped | Peak extra live heap bytes System / scoped |
| --- | ---: | ---: | ---: | ---: |
| 21 fields | 9.4 / 9.9 / 12.3 | 9.3 / 9.6 / 13.2 | 20 / 17 | 17,864 / 11,648 |
| 1,024 fields | 875.9 / 1042.1 / 1160.1 | 887.9 / 1084.4 / 1168.6 | 161 / 161 | 1,418,668 / 1,418,668 |
| 21 after unload | 9.3 / 9.5 / 11.1 | 9.3 / 9.4 / 10.8 | 20 / 17 | 17,864 / 11,648 |

The entries above are medians of per-process percentiles. Rotation balances run positions but gives some pairs the same predecessor frequently. The stress median changed direction between the contended and quiet runs even though all three lists overflowed in both. The small case cut three heap requests, and its p99 increased in the quiet set. Keep the direct writer in the viewer. The arena remains a separately reproducible experiment with no established frame-time benefit.

The current worktree at `F:/MundusEngine/.worktrees/environment-render` holds both sets under `artifacts/grass-allocator/`. The `9acd894/` directory contains `count.log`, `samples-1.log` through `samples-5.log`, the first timing run, viewer check and default field tests. The `4e587e3/` directory contains `scoped-count.log`, `scoped-fields-tests.log`, `scoped-samples-1.log` through `scoped-samples-5.log` (contended) and `quiet-scoped-1.log` through `quiet-scoped-5.log`. These are local artifacts.

From a clean checkout of `codex/grass-borrowed-scratch-experiment` containing `4e587e3`, run the standalone fork with Rust 1.100 on Windows:

```powershell
$env:CARGO_TARGET_DIR = Join-Path $PWD 'target/grass-scoped-probe'
$manifest = 'vendor/bevy_grass/Cargo.toml'
cargo test --manifest-path $manifest --release -j 2 --lib --features scoped-rebuild fields::tests:: -- --test-threads=1
cargo test --manifest-path $manifest --release -j 2 --lib --features probe-count,scoped-rebuild fields::tests::probe::dirty_rebuild -- --ignored --nocapture --test-threads=1
$env:MUNDUS_GRASS_RAW = '1'
foreach ($run in 1..5) {
    cargo test --manifest-path $manifest --release -j 2 --lib --features rebuild-probe,scoped-rebuild fields::tests::probe::dirty_rebuild -- --ignored --nocapture --test-threads=1
}
```
