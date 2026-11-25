# Mundus VFS

A `Vfs` resolves logical resources from ordered mounts, with the last matching mount winning. Absence allows fallback to earlier mounts. A read error in the winning mount is terminal. Loose reads observe the live filesystem. Packed mounts retain immutable catalog snapshots. [Source map and pack format](src/README.md)

```powershell
cargo run --locked -p mundus-vfs --bin mundus-pack -- pack data/portal-lab local-data/raw-example
cargo run --locked -p mundus-vfs --bin mundus-pack -- repack data/portal-lab local-data/raw-example
```

Both commands publish a complete prepared namespace. Transform authored records with the [cooker](../mundus-cook/README.md). [Synthetic I/O probes](examples/README.md) · [Integration tests](tests/README.md)
