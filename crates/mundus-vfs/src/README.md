# VFS implementation and pack v1

- [lib.rs](lib.rs) owns portable key validation, mount precedence, namespace conflict checks, fingerprinting and checked resource reads. Keys are lowercase ASCII, slash-separated, and reject empty or unrepresentable components and DOS device names. Loose mounts require trusted roots and stable input directories during publication.
- [catalog.rs](catalog.rs) owns the versioned index codec, catalog validation, and content-addressed shard identity.
- [publish.rs](publish.rs) owns full publication and manifest-checked delta publication, including private repair and atomic commit. [Pack CLI](bin/README.md)

Use half-open, resource-relative byte ranges. `read_range_exact_measured` checks the declared resource length and reads on the same open handle. Measured reads count requested loose bytes or whole verification blocks touched by packed requests. Metadata, read-ahead and physical device traffic fall outside the counter. `range_read_bound` estimates the payload cost without I/O.

Use `ResourceFingerprint::from_bytes` for resource bodies already in memory. Use `Vfs::resource_fingerprint` to resolve the winning mount and obtain a fingerprint within a read grant.

## Pack layout

All integers are unsigned little-endian. Digests are 32 raw BLAKE3 bytes.

| `active.idx` field | Encoding |
| --- | --- |
| Header | Magic `MUNDUSPK`, version u32, entry count u64 |
| Entry, sorted by key | Key length u16, key bytes, shard digest, offset u64, length u64, resource digest |
| Integrity for resources over 64 KiB | Digest per consecutive block of at most 64 KiB within the resource |
| Footer | Digest of all preceding catalog bytes, followed by EOF |

A shard concatenates raw resource bodies and is named `<blake3-hex>.raw`. Resource identity is independent of shard layout. Each touched verification block is checked. Publication writes changed bytes to immutable shard names before atomically replacing `active.idx`. Repack rehashes inputs and validates retained bytes before reusing extents. Previously mounted readers retain their old catalog and require its referenced shards. The publisher leaves prior shards available. Ship the empty `catalog.lock` with the active index and its referenced shards.

Private generated stores can validate each referenced shard against its physical digest under the publisher lock. The scrub atomically drops the damaged shards' entries so the producer can regenerate them. It leaves healthy entries and prior shard paths in place. Publications derived from an earlier private catalogue can require its exact digest in addition to the logical marker.

An installed loose asset mount uses a dedicated [private mirror](publish/mirror.rs). Publication hashes the loose sources, retains matching entries, and scrubs retained shards whose size or modification stamp changed. Reads verify the touched integrity blocks. The published mount pins its catalogue for the session, so replacing a loose file takes effect at the next admission.

The private `native-resources/` mount serves importer outputs alongside private forest geometry. Package-relative lookups use only the selected authored mount. Derived mounts participate in ordinary resource reads while authored identity and precedence remain available separately.

On Windows the scrub overlaps independent shard opens. It uses up to one worker per 64 referenced shards, capped by available CPU parallelism and eight workers. Each worker owns one open file and one 64 KiB buffer and checks the physical digest through EOF. The publisher joins workers under the existing lock before applying invalidations. Withdrawal or a fatal I/O error leaves the active catalogue intact. Normal resource reads retain the mounted snapshot and verify each touched block.

Guarded delta publication checks a cheap request predicate during lock waits and validates the source proof under both locks immediately before replacing the catalogue. The delta receipt carries the committed catalogue digest for readback checks.

The raw layout supports checked subresource reads and incremental snapshots with stable offsets for retained entries. [Synthetic I/O probes](../examples/README.md)
