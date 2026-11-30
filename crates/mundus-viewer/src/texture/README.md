# Texture streaming

[texture.rs](../texture.rs) chooses mips from active views and owns tail
reads, uploads, and publication into placement materials. A replacement can
overlap the current prepared tail until its binding is ready.
[Material binding](../stream/material_textures.rs) · [Shared memory](../memory/README.md)

Read-ahead batches independent tail reads and renderer handoffs. Time and byte
allowances bound batches, and the shared memory ledger charges every staged tail.
The worker pool services multiple reads between updates. With read-ahead
enabled, completed reads can use any remaining staging allowance before
PostUpdate asset events release the frame's extraction inputs. This handoff
checks demand again after any intervening forest coverage changes. Upload
acknowledgement still confirms the prepared image identity before sampling
and fences the upload staging charge. Main-view materials
without base color get first use of available slots, followed by missing
material channels and mip refinements. Completed first tails can still bind
after a requested mip change while the slot remains demanded.
A denied first tail keeps a shared coverage claim while its slot still needs
main-view coverage. The texture owner withdraws that claim before reclaiming
retained tails when the slot loses its main-view role.

Initial coverage and portals use exact projection. After startup, placement
samples request a coarser mip around the eye where it avoids a packed read
block. Only those candidate groups are projected into the live color views
to prioritize refinement. Small tails stream at their full estimated quality
once. Authored replacement materials inherit the source
mesh's refinement, and retained forest products supply their existing mip
floors. The texture owner applies changed placement slots and mesh material
dependencies to its existing mip goals. A forest-floor or live-view refinement
change revisits only the slots whose inputs changed. Startup, exact projection,
and skipped aggregate revisions rebuild from current inputs. A finer resident tail covers a coarser request and stays bound. The
stream can also finish an in-flight refinement after the eye turns away while
memory allows. Reuse the smallest confirmed standby tail that meets the request
when available. Shared pressure can replace an active tail with a smaller
allocation, using the current demand, source, and incumbent identity checks at
publication.

An ordinary upload can lose its original binding request while awaiting GPU
confirmation. Confirmed, unchanged backing from an immutable pack can enter
unbound standby on its existing lease when shared pressure allows it. Only
current demand can promote it to a material binding. A stale read still drains
without staging its payload.

Current tails remain on installed materials outside the view and share the same
reclaim budget as unbound standby. Authored retention settings give recent and
opaque baseline tails priority during reclaim. Binding ownership or source
validity changes end ordinary retention.

- [view.rs](view.rs) projects texture-bearing bounds onto each consumer's view
  and accounts for clipped, prefetched, and reflected views.
- [tail.rs](tail.rs) defines the physical image recipe and validates the
  prepared tail identity.
- [retention.rs](retention.rs) tracks current owners, holds, and reusable
  standby textures. [pressure.rs](pressure.rs) selects bounded replacements
  during pressure relief.
- [trace_file.rs](trace_file.rs) writes optional texture streaming evidence.
  The trace records elapsed microseconds on one monotonic clock.
  `read_completed_us` measures worker completion. The `read` event records
  staging into image assets. `gpu_ready` observes the prepared image during
  a later extraction, while `material_main` and `material_portal` record
  CPU material changes ahead of render material preparation. `stale_reason`
  gives the first observed cause when a job loses publication authority. Set
  `mundus_texture_publication=info` in the log filter of a Tracy build to
  join staging, prepared images, CPU bindings and prepared materials by
  asset identity. The startup material witness checks the exact queued
  main-view material and its bind group for a captured placement.
- [tests.rs](tests.rs) covers exact mip-tail layouts, admission cost, priority,
  readiness, and release.
