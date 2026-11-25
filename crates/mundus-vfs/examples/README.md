# Synthetic VFS probes

Both examples generate deterministic payloads and require a fresh corpus directory. Build with `--locked --release`. Use separately launched reader processes, the same corpus and worker counts, and record cache state, OS and volume. Each program reports its argument syntax when invoked without arguments.

- [pack_probe.rs](pack_probe.rs) compares whole-entry reads from 257 resources across raw, ZIP STORE, and loose backends with one or four workers. `prepare <dir>` creates the corpus. `raw|zip|loose <dir> <workers>` validates and times warm reads.
- [range_probe.rs](range_probe.rs) compares matched packed and loose range reads across 4,096 192 KiB resources. `prepare <dir>` creates the corpus. `raw|loose <dir> <workers>` warms distinct requests before timed, seeded plans. `repack <dir>` changes one resource and verifies both generations and the loose override. Run repack last.
