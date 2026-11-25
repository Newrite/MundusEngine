# Grass rebuild allocation

The grass fork emits changed entries directly into an exactly sized published table. A previously published `FieldTables` can still be held by Render while a new one is assembled. Sort, gather and plan borrows last one rebuild call. Asset caches, asynchronous jobs and GPU buffers have separate completion boundaries. This rules out a shared frame reset for their allocations. [Grass rebuild](../../vendor/bevy_grass/src/fields.rs) · [Viewer field construction](../../crates/mundus-viewer/src/grass.rs)

## Historical controls

The CPU fixture ran the actual Bevy rebuild, including cache and publish. It forced dirty styles on 21 fields, grew to 1,024 fields with mixed species counts, and shrank to 21 while retaining the previous snapshot. It checked shader-encoded data, image identity, slots and generations. Windows MSVC, Rust 1.100.0, Bevy 0.20.1 and Ryzen 7 5800X3D were used. Times are medians of five per-process percentiles (µs). Heap calls and live bytes were collected separately on the rebuild thread.

| Revision and comparison | Observation |
| --- | --- |
| `9acd894`, fresh per-field lists versus direct exact output | At 1,024 fields, heap calls fell from 1,185 to 161, p95 from 1,180.5 to 1,111.7 µs. On shrink, the new snapshot's field entry capacity fell from 834,912 to 6,048 bytes. A reusable list and a 2 KiB stack hybrid were also tested. The hybrid spilled for 125 large species mixtures and had a worse stress p95 than the fresh control. |
| `4e587e3`, three borrowed lists in a shared 8 KiB scoped hybrid versus standard allocation | Small-fixture heap calls fell from 20 to 17 and p99 rose from 12.3 to 13.2 µs. Both paths made 161 calls at 1,024 fields, where the lists overflowed the hybrid. All compared outputs matched. The viewer kept direct emission and standard scratch allocation. |

The measurements establish outcomes for the rebuild system. Viewer presentation, driver allocations and process working set require a representative route. Flax's renderer pool separates logical arena reset from physical return. Godot's Jolt allocator is scoped to one dependency-ordered physics update. Both reinforce choosing a scratch lifetime from its consumer dependencies. [Flax source](https://github.com/FlaxEngine/FlaxEngine/blob/533d9332f34a98f1e858203cfca390ac94538c45/Source/Engine/Renderer/RenderList.cpp#L238-L309) · [Godot source](https://github.com/godotengine/godot/blob/4.4-stable/modules/jolt_physics/spaces/jolt_temp_allocator.cpp#L66-L119)

## Reproduction

Run these commands from the first pinned revision with a separate target directory. The first measures time, the second measures heap requests. Set `MUNDUS_GRASS_RAW=1` to emit timing samples. For the second pinned revision, append `scoped-rebuild` to the feature lists.

```powershell
$env:CARGO_TARGET_DIR = Join-Path $PWD 'target/grass-rebuild-probe'
cargo test --manifest-path vendor/bevy_grass/Cargo.toml --release -j 2 --lib --features rebuild-probe fields::tests::probe::dirty_rebuild -- --ignored --nocapture --test-threads=1
cargo test --manifest-path vendor/bevy_grass/Cargo.toml --release -j 2 --lib --features probe-count fields::tests::probe::dirty_rebuild -- --ignored --nocapture --test-threads=1
```

The original report includes the variant table, test passes, additional benchmarks and ignored artifact locations. See `git show d87c85c4:docs/references/grass-rebuild-allocation.md`.
