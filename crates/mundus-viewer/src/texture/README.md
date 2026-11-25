# Texture streaming

[texture.rs](../texture.rs) chooses mips from active views and owns tail
reads, uploads, and publication into placement materials. A replacement can
overlap the current prepared tail until its binding is ready.
[Material binding](../stream/material_textures.rs) · [Shared memory](../memory/README.md)

Read-ahead batches independent tail reads and renderer handoffs. Time and byte
allowances bound batches, and the shared memory ledger charges every staged tail.
The worker pool services multiple reads between updates. Main-view materials
without base color get first use of available slots, followed by missing
material channels and mip refinements. Completed first tails can still bind
after a requested mip change while the slot remains demanded. Pressure
replacements keep their exact demand and incumbent identity checks.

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
- [tests.rs](tests.rs) covers exact mip-tail layouts, admission cost, priority,
  readiness, and release.
