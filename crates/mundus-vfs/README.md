# Mundus VFS and pack v1

A mount addresses one logical namespace. Each texture mip and mesh LOD has its own authored key. Mounts resolve from last to first. A missing key permits lookup in the next mount. An unreadable winning file, a missing referenced shard, or a file/directory collision returns an error. Enumeration also rejects a key that is a file in one layer and a parent of another file in a different layer. Empty directory trees occupy no logical names in either backend. Loose inputs are live. A packed mount retains the catalog it opened.

Keys consist of lowercase ASCII letters, digits, dots, underscores and hyphens in slash-separated components. Components must be nonempty, fit 255 bytes, and end with a character other than a dot. DOS device names are reserved even with an extension. The binary key length fits a little-endian u16. The public validator checks these rules. Loose enumeration rejects unrepresentable names, symlinks, special files and Windows reparse points. Use trusted mount roots and stable source directories during publication. Concurrent hostile filesystem mutation would require a handle-relative sandbox.

```text
mundus-pack pack   <loose-dir> <pack-dir>
mundus-pack repack <loose-dir> <pack-dir>
```

Both commands publish the complete source namespace. A cooker can call `publish(&vfs, output)` with multiple source mounts. `read_range` takes a half-open resource-relative u64 range. `read` materializes one resource. `copy_to` and publication stream payloads in 64 KiB blocks. The in-memory index scales with key count and integrity block count.

`read_range_measured` also reports payload bytes read to serve the request. Loose reads report the requested length. Packed reads report the total size of the intersected integrity blocks, including the shorter last block. An empty range reads zero payload bytes. The measurement counts bytes read by the VFS and excludes filesystem metadata, OS read-ahead, and physical device I/O. `Vfs::range_read_bound` computes the worst-case payload cost from the range and resource length without I/O. `resource_len` resolves the visible length, and `copy_exact_to` checks that length against the caller's expected size before streaming and validating the payload.

## Layout and publication

All integers are unsigned little-endian. Digests are 32 raw BLAKE3 bytes.

| active.idx field | Encoding |
| --- | --- |
| Header | Eight ASCII bytes `MUNDUSPK`, version u32 (1), entry count u64 |
| Each entry, sorted by key bytes | key length u16, key bytes, shard digest, offset u64, length u64, resource digest |
| Integrity blocks for entries larger than 64 KiB | One digest per consecutive block of up to 64 KiB of that resource |
| Footer | Digest of all preceding catalog bytes, followed by EOF |

Mount rejects unsupported versions, unsorted or duplicate keys, malformed entries, overflowing extents, checksum failures and trailing bytes. A shard contains raw concatenated resource bytes and is named `<lowercase BLAKE3 hex>.raw`. A read checks the extent against the file and verifies each touched block. A range smaller than one block can read up to two boundary blocks of additional data. Shard boundaries have no effect on resource identity.

Publishers take an OS file lock on `publish.lock`. Fresh builds group sorted keys into 16 MiB target shards. An individual large resource occupies one larger shard. Repack retains offsets of unchanged entries and writes changed or new entries into new shards. It rehashes source candidates and validates retained payload bytes. A no-change publish scans the corpus and skips shard and catalog writes. A fresh build is deterministic. The physical layout after incremental updates depends on edit history.

Candidate files are created on the destination volume, synced, and promoted to immutable names before the same-directory atomic replacement of `active.idx`. Ship the empty `catalog.lock` alongside the active catalog and its referenced shards. Mounts share this lock while opening their catalogs, and the publisher takes it exclusively for the replacement. Previously mounted readers remain independent of this lock. Unix also syncs the directory at both publication boundaries. The Windows checks cover application interruption and reader visibility. Sudden power loss across filesystem metadata writes has not been tested. Shards left by prior snapshots and interrupted writers remain available. Reclamation requires a separate retention policy.

## Container decision and warm probe

The first runtime uses raw shards for mixed-version snapshots, checked range reads, and incremental updates that preserve old offsets. ZIP STORE supports independent entries, mature tooling and a central directory. A sharded ZIP scheme could also support incremental updates, with an additional cross-archive catalog and publication protocol. SQLite BLOBs offer transactions and indexed lookup with database page granularity. SQLite was considered qualitatively.

```powershell
cargo build --release -p mundus-vfs --example pack_probe
$probe = ".\target\release\examples\pack_probe.exe"
& $probe prepare .\pack-corpus
foreach ($w in 1,4) {
    foreach ($mode in 'raw','zip','loose') { & $probe $mode .\pack-corpus $w }
}
```

Use a new output directory. The probe creates 257 original products of 4, 8, 16, 32 and 64 KiB, totaling 6,488,064 bytes. ZIP uses zip 0.6.6, STORE and forced ZIP64 sizes in local entry headers. This small archive fits a normal central-directory footer. Each standalone run verifies the corpus, then opens a mount per worker. The workers collectively issue 4,112 full independent requests in the same permuted order. Quantiles use nearest ranks. The mount column is the slowest worker mount. File-read bytes for ZIP are counted underneath its buffered reader. For raw and loose they are the sum of complete, unbuffered payload reads. OS metadata I/O and physical media traffic are outside those counters.

One warm run on Windows 10 Pro for Workstations 19045, Ryzen 7 5800X3D, local NTFS F: drive, Rust 1.99.1 release, 2026-11-19. Each mode requested 103,809,024 bytes. Peak working set is the maximum Windows process peak observed by a parent polling at 5 ms, including verification.

| Backend | Workers | Mount µs | p50 µs | p95 µs | p99 µs | File read bytes | MiB/s | Peak working set bytes |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Raw | 1 | 454.7 | 49.6 | 112.6 | 123.6 | 103,809,024 | 397.9 | 4,034,560 |
| ZIP STORE | 1 | 243.0 | 8.5 | 27.1 | 33.4 | 174,587,904 | 2,050.1 | 4,132,864 |
| Loose | 1 | 82.6 | 144.7 | 173.8 | 214.6 | 103,809,024 | 160.4 | 3,895,296 |
| Raw | 4 | 801.5 | 178.7 | 242.2 | 282.0 | 103,809,024 | 527.0 | 5,279,744 |
| ZIP STORE | 4 | 342.6 | 20.2 | 65.2 | 90.1 | 174,587,904 | 3,515.5 | 5,431,296 |
| Loose | 4 | 159.3 | 170.3 | 236.9 | 278.4 | 103,809,024 | 534.3 | 4,743,168 |

First publish took 119.463 ms for one raw shard and 68.907 ms for ZIP. Raw no-change repack took 61.895 ms, reused 257 entries, and wrote zero payload bytes. A separate integration test changes one 6-byte product and checks that exactly 6 bytes are written while both catalog generations remain readable.

ZIP led warm request throughput in this run. Its reader retains a file handle per worker and verifies ZIP CRCs. The raw implementation reopens a shard for each request and verifies BLAKE3. The raw layout's initial justification is its publication and subresource integrity behavior. Cold-device latency, full-scale catalogs, long edit histories, and frame-time impact need separate measurements.
