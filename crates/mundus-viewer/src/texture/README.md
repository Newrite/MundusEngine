# Texture streaming

[texture.rs](../texture.rs) chooses mips from active views and owns tail
reads, uploads, and publication into placement materials. A replacement can
overlap the current prepared tail until its binding is ready.
[Material binding](../stream/material_textures.rs) · [Shared memory](../memory/README.md)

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
