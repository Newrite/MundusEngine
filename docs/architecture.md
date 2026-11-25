# Architecture

The [workspace map](../crates/README.md) leads to the implementation for each owner.

## Records, publication and runtime

`mundus-world` owns record validation, identity, transforms, resource keys and the shared authoring/cooked contract. World and user-layer versions advance together. Editor operations edit that model and save a sparse user layer. The cooker validates the effective records, converts assets incrementally and publishes the index and addressed products. In game, the packed index and spatial placement pages can be consumed as demand arrives. A cooked loose tree shares the runtime readers. Raw loose authoring remains an editor input. An optional authoring-provenance pack can back editor startup.

`mundus-vfs` resolves canonical keys and exact subresource ranges across ordered mounts. The last applicable mount wins and errors in the selected resource propagate. Packed mounts hold their original catalog across atomic publication. Physical shard movement leaves logical keys unchanged. The [VFS format](../crates/mundus-vfs/README.md) owns the validation, publication and range accounting contract.

In the viewer, view requirements drive spatial demand. Work is staged through bounded request admission, I/O and decode, preparation and GPU confirmation. Runtime paths use current source and generation checks before publication. Identity and staging lifetime follow the originating request even when its result becomes stale. Per-view coverage can refer to shared allocations. The main, portal and shadow views can prefer different detail while sharing data. Regional HLOD substitution requires qualified coverage and a viable fallback. See [viewer source](../crates/mundus-viewer/src/README.md) and [shadows](lighting/shadows.md).

Terrain uses coarse required pages, optional fine pages and a distant overview cut. Neighbor seams and accepted motion depend on confirmed coverage. A dirty editor seam is published with its affected neighbors once the replacement set is ready. Retired generations serve ongoing work through their completion boundary. The [terrain source map](../crates/mundus-viewer/src/terrain/README.md) leads to selection, editing, confirmation and retirement.

## Resource ownership

`memory::Account` owns logical residency and host staging admission. Logical counters, actual allocation growth and sampled native process headroom are separate quantities. Specialized backing owners report descriptor growth once per allocation. Reuse is planned before reserving the complete backing needed for a replacement while the prior allocation remains live. Shared slab ranges can only return physical headroom if their backing can detach. Staging stays charged while a read or queue-owned copy can still complete. Retirement uses release evidence and the queue fence.

Retention eligibility is about source validity, compatible detail and safe fallback. Residency pressure can choose a reclaimable candidate and pace evictions with projected return. Observed capacity then governs further native admission. Vulkan and DX12 native samples have different contracts. A backend without usage reporting uses managed ownership and in-flight allocations to estimate capacity pressure. An allocation already included in a sample can remain conservatively charged until a later sample resolves its ordering. See [memory source](../crates/mundus-viewer/src/memory/README.md) and [residency coverage](residency.md).

## Space and portals

Stable placement keys refer to a space and local pose. Portal sides carry a rigid frame and opening dimensions, with positive local Z on the room side. The camera transform is `target * rotate_y(pi) * inverse(source) * camera`. A prepared crossing from positive to negative local Z inside the aperture transforms the remaining movement. The guard prevents recrossing during the same transition. A cold or failed destination holds motion on the available side. The extra view uses its own clipping/projection and target and composites through the aperture with main-view occlusion. Two reusable layers cover the resident pair. The viewer limits the extra view to one level.

## Design notes from source comparisons

Per-view visibility and simple async asset examples leave publication generations, lifetime and range admission to the engine. Flax and the streaming talks illustrate shared asset residency with per-view detail and a separation of I/O, preparation and activation. A floating origin can address coordinate precision when required by world extents. It leaves catalog admission and redundant instance uploads as separate costs. See the [reference index](references/INDEX.md).

Terrain flight observations separated boundary waits caused by scheduling from those awaiting actual GPU coverage. Early publication and directional prefetch can reduce the former. The motion guard still checks current confirmed coverage. The archived matched A–B–B–A comparison at `89a6dfd` showed fewer held rows with early publication and similar display tails for comparable moving samples. Retain that distinction when testing new scheduling changes. See `git show d87c85c4:docs/goals/tamriel/TERRAIN_HOLD_EVIDENCE.md`.
