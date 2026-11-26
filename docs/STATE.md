# Current capabilities and limits

The cooker publishes indexed worlds from authored records. The viewer streams terrain, placement pages, mesh LODs and texture mips for the main and portal views under shared residency budgets. Portal Lab supports editing, undo/redo, saving a user layer and cooking it for play. Coastal Highlands and Expanded provide generated worlds for traversal and pressure workloads. [Architecture](architecture.md) · [Workloads](benchmarks.md)

- **World import and scale.** The full Tamriel exterior import, independent coverage reconciliation, and target-world startup and traversal acceptance are deferred. [World milestone and budgets](requirements.md)
- **Editor and portals.** Direct picking inside a packed draw batch, full-scale terrain and placement editing, and per-view attribution of physical portal memory remain open. [Editor](../crates/mundus-viewer/src/editor/README.md) · [Residency](residency.md)
- **Lighting and shadows.** The Continental profile streams qualified regional canopy meshes into C3 independently of visual assets. Authenticated packed regions defer their covered stock casters before extraction. The same stock fallback handles live editor changes and regional GPU eviction. Continuous low-sun receiver validation remains open. [Lighting scope](lighting/README.md)
