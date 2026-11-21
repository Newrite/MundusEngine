# Cooked Placement Pages Implementation Plan

**Goal.** Cook and verify independently readable spatial placement pages for Coastal Continental through packed and loose VFS mounts.

**Architecture.** An opt-in derivative adds one metadata/index resource per space and independently addressable placement pages. The cooked world index and scene schema remain at version 7. The derivative reader validates its own current version and uses the normal world index for assets, space bounds and portal ownership.

## Contracts

- Preserve authored placement IDs, poses, base IDs, markers and provenance after applying sparse edits. Use existing world IDs, space IDs and base IDs in the derivative.
- Group by floor-divided XZ placement origin in a fixed 256 m grid. Sort IDs within each cell and split dense cells into pages of at most 1,024 records. Signed cell coordinates cover the existing finite f32 pose domain. This storage partition imposes no limit on room or cell population.
- Put deterministic resource keys under a world/space-specific prefix using the BLAKE3 digest of the validated IDs. The page ID is its cell and shard number. Treat the page ID as a storage address and `(space, placement.id)` as authored identity.
- A small index carries terrain and sun, page IDs, conservative world-space geometry bounds, sorted stable base dependencies, counts, exact byte lengths and BLAKE3 page digests. Variable-sized grass and water records use one independently verified environment product. Coastal's existing cooked scene uses 2,813,878 bytes for grass and 256 for water, so loading those records with the placement index would dominate the near-read cost. Validate ordered unique descriptors, shard coverage, placement totals, scope and dependencies during index decode, and revalidate exact length, digest, row ordering, cell assignment, bounds and base dependencies for each requested page.
- Use the same writer for both modes after sparse edits and scene/terrain production, and preserve the staged publication rules. The default cook keeps its existing resource set. An opted-in cook also keeps the full scene available for existing consumers. Reject collisions between authored resource paths and the derivative namespace in the opt-in mode.
- Use the geometry bound contract already applied to rigid and skinned placement validation. Select pages by conservative XYZ overlap so protruding geometry still contributes across a cell boundary.

## Tasks

- [x] Add an end-to-end Portal Lab test which cooks edited placements in both modes, loads pages through their real mounts after losing access to the scene key, and checks metadata and stable records against the cooked scene. Cover invalid page/version/scope inputs and bounded dense-cell partitioning.
- [x] Implement the page producer and consumer in `mundus-world`. Wire opt-in packed and loose publication in `mundus-cook`. Keep normal-path validation and cook behavior.
- [x] Verify format and test suites. Re-cook a copy of Coastal Continental with the option and compare whole-scene bytes against index plus near-spawn pages. Record placement and page totals, bytes, timing and memory with the fixture and query bounds.
- [x] Document the reader contract for viewer workers. Keep page admission scheduling and actual viewer coverage for the next integration, with per-generation render acknowledgement and retirement measured there.

## Headless evidence

The grounded Coastal Continental authoring fixture cooked into a separate pack. A complete read of the final pack matched all 484,108 canonical placements and the room metadata across 1,480 placement pages. The near-spawn query used XZ bounds [2080, 2336] × [5610, 5866] and the space's full Y extent. It selected three pages containing 95 placements.

| Packed resource or stage | Near-spawn read | Full-scene read |
| --- | ---: | ---: |
| Placement index | 591,144 B | |
| Placement page payloads | 14,127 B | |
| Total selected room payload | 605,271 B | 75,397,161 B |
| Room read and validation, median | 3.766 ms | 519.003 ms |
| Sampled peak working set, median | 26,243,072 B | 211,578,880 B |

These are three warmed release subprocesses per method on Windows and a Ryzen 7 5800X3D, with possible concurrent LOD work. Packed catalog mount measured 49.8–63.1 ms in those samples, outside the room-stage times. Process working set includes the catalog. The near query excludes the separate 2,814,175 B environment resource. The complete derivative adds 76,076,192 logical bytes while legacy consumers still use the full scene.

Republishing the final split over the earlier prototype reused 61,265 entries and wrote two resources totaling 3,405,319 bytes. Preparation and publication took 73.168 s and 11.871 s in that warmed cook, with a sampled peak working set of 542,199,808 bytes. Portal Lab also verifies identical packed and loose snapshots, unchanged legacy resource bytes, and zero writes on a repeated opt-in pack.

```powershell
cargo build --locked --offline --release -j 3 -p mundus-cook --bin mundus-cook -p mundus-world --example placement_page_probe
$source = 'local-data/coastal-highlands/authoring-continental-grounded'
$pack = 'target/placement-pages-proof/coastal-pack'
target/release/mundus-cook.exe --placement-pages $source $pack
target/release/examples/placement_page_probe.exe packed $pack near
target/release/examples/placement_page_probe.exe packed $pack full
target/release/examples/placement_page_probe.exe packed $pack verify
```

## Viewer handoff

Open `PlacementPages` with the validated `Arc<WorldIndex>` from the same mounted snapshot. The handle pins that VFS mount and already has the terrain layout and sun. Hand the handle to workers through an `Arc`. Use `read_metadata` for the independently checked water and grass records and `read_page` for individually checked placement batches. A page advertises base IDs and its payload digest. Asset dependency resolution still uses the pinned world index.

The room root owns its portal state, terrain and admission generation. Track page work by space, page ID and admission generation. The payload digest identifies the serialized placement rows. Give a new mount a new generation so unchanged row bytes can still pick up changed assets. A page read performs one shared geometry check using the existing primitive, mesh and skinned bounds.

Use the union of conservative demand from the main view, active portals, shadow casters and ray-traced geometry. Prepare the requested pages on workers, apply them through budgeted room-owned commands and acknowledge per-page readiness from Render. Keep the previous ready coverage until the replacement is ready. Discard completions for abandoned generations and release page assets only after their owners retire. Picking and authoring continue to use the placement ID within the space.

Check a near launch with identical visible content and growing distant placement counts, then traversal, return, and cancellation with in-flight loads. Measure queue delay, worker I/O and decode, actual ECS apply, Render Prepare, upload, and coverage for each generation. The headless probe measures the storage and validation path.

Reference [streaming audit](BEVY_STREAMING_AUDIT.md#2-индекс-по-размещениям-строится-после-чтения-всей-комнаты).
