# Shared streaming memory

[memory.rs](../memory.rs) configures pressure management across the streaming
and render allocators. Consumers retain ownership of their resource lifetimes.
Capacity depends on native observations, resumable demands, and reservations
for allocations and safe retirement.

- [ledger.rs](ledger.rs) accounts for backing and consumer leases, protects
  required coverage, and grants growth or reclamation.
- [physical.rs](physical.rs) charges new backing against the latest physical
  memory observation. Successful creations remain charged until a newer
  observation replaces that epoch.
- [platform.rs](platform.rs) samples native GPU memory through the active
  Vulkan or DXGI backend where supported.
- [staging.rs](staging.rs) estimates operation payload and staging sizes. The
  ledger separately accounts for allocation backing.
- [pressure_route.rs](pressure_route.rs) applies staged limits to normal runtime
  for reproducible pressure checks.
