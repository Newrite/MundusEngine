# Synthetic VFS probes

Both examples generate deterministic payloads and require a fresh corpus directory. Build with `--locked --release`. Use separately launched reader processes, the same corpus and worker counts, and record cache state, OS and volume. Each program reports its argument syntax when invoked without arguments.

- [pack_probe.rs](pack_probe.rs) compares whole-entry reads from 257 resources across raw, ZIP STORE, and loose backends with one or four workers. `prepare <dir>` creates the corpus. `raw|zip|loose <dir> <workers>` validates and times warm reads.
- [range_probe.rs](range_probe.rs) compares matched packed and loose range reads across 4,096 192 KiB resources. `prepare <dir>` creates the corpus. `raw|loose <dir> <workers>` warms distinct requests before timed, seeded plans. `repack <dir>` changes one resource and verifies both generations and the loose override. Run repack last.

## Historical results

On 2026-11-19 the warm range probe on a Ryzen 7 5800X3D, Windows 10 build 19045, SATA Samsung SSD 870 EVO and Rust 1.99.1 release returned 199.2 MiB/s packed and 145.6 MiB/s loose at one worker, and 702.7 vs 468.6 MiB/s at four workers (medians of three runs). Each run requested 512 MiB. Packed reads verified 3 GiB of blocks, a 6× payload amplification. No-change repack reused all 4,096 entries and wrote zero payload bytes. One changed resource wrote 196,608 bytes in one shard. A package test overlapped one pass.

The early whole-entry comparison on the same CPU and OS measured 397.9 MiB/s raw, 2,050.1 MiB/s ZIP STORE and 160.4 MiB/s loose at one worker from a 6.2 MiB warm corpus. This was one run on local NTFS. ZIP held open a handle per worker, while raw opened the shard per request.

These figures apply to their original warm synthetic workloads. Full methodology and tables are in the history of this crate README at Git commits `cdd3cebf` (range) and `8e1b339e` (whole-entry). The range run logs, if available locally, are in `artifacts/range-probe-20261119/`.
