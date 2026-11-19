# Mundus VFS and pack v1

A mount addresses one logical namespace. Texture and mesh indices describe resource-relative ranges within keyed payloads. A single texture or mesh payload can hold multiple mips or LODs. Mounts resolve from last to first. A missing key permits lookup in the next mount. An unreadable winning file, a missing referenced shard, or a file/directory collision returns an error. Enumeration also rejects a key that is a file in one layer and a parent of another file in a different layer. Empty directory trees occupy no logical names in either backend. Loose inputs are live. A packed mount retains the catalog it opened.

Keys consist of lowercase ASCII letters, digits, dots, underscores and hyphens in slash-separated components. Components must be nonempty, fit 255 bytes, and end with a character other than a dot. DOS device names are reserved even with an extension. The binary key length fits a little-endian u16. The public validator checks these rules. Loose enumeration rejects unrepresentable names, symlinks, special files and Windows reparse points. Use trusted mount roots and stable source directories during publication. Concurrent hostile filesystem mutation would require a handle-relative sandbox.

```text
mundus-pack pack   <loose-dir> <pack-dir>
mundus-pack repack <loose-dir> <pack-dir>
```

Both commands publish the complete source namespace. A cooker can call `publish(&vfs, output)` with multiple source mounts. `read_range` takes a half-open resource-relative u64 range. `read` materializes one resource. `copy_to` and publication stream payloads in 64 KiB blocks. The in-memory index scales with key count and integrity block count.

`read_range_measured` also reports payload bytes read to serve the request. Loose reads report the requested length. Packed reads report the total size of the intersected integrity blocks, including the shorter last block. An empty range reads zero payload bytes. The measurement counts bytes read by the VFS and excludes filesystem metadata, OS read-ahead, and physical device I/O. `Vfs::range_read_bound` computes the worst-case payload cost from the range and resource length without I/O. `resource_len` resolves the visible length. When a product index supplies the expected total length, `read_range_exact_measured` checks that length and reads the range from the same open resource. `copy_exact_to` applies the same length check before streaming the complete payload.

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

## Warm subresource range probe

The probe generates 4,096 original deterministic payloads of 192 KiB each
(768 MiB total). The synthetic payloads exercise VFS indexing independently of
the texture and mesh decoders. Each key has two disjoint ranges. The 24 KiB
range begins 52 KiB into the resource plus up to 1,023 bytes of per-key jitter,
and crosses a 64 KiB integrity boundary. The 8 KiB range begins at 136 KiB plus
the same jitter and fits in a single block. Four seeded shuffles of the 8,192
unique requests yield 32,768 timed reads (512 MiB requested). Both backends
use the same plans. The worker threads share one VFS mount.

```powershell
cargo build --release --offline --locked -p mundus-vfs --example range_probe
$probe = (Resolve-Path .\target\release\examples\range_probe.exe).Path
$corpus = Join-Path $PWD 'local-data\range-probe'
$logs = Join-Path $PWD 'artifacts\range-probe'
New-Item -ItemType Directory -Force (Split-Path $corpus), $logs | Out-Null

function Invoke-RangeProbe($tag, $commandArgs) {
    $out = Join-Path $logs "$tag.txt"
    $err = Join-Path $logs "$tag.stderr.txt"
    $process = Start-Process -FilePath $probe -ArgumentList $commandArgs -WindowStyle Hidden -PassThru -RedirectStandardOutput $out -RedirectStandardError $err
    $peak = 0L
    while (!$process.HasExited) {
        $process.Refresh()
        try { $peak = [Math]::Max($peak, $process.PeakWorkingSet64) }
        catch [System.InvalidOperationException] { if (!$process.HasExited) { throw } }
        Start-Sleep -Milliseconds 5
    }
    $process.WaitForExit()
    Add-Content -LiteralPath $out "peak_working_set_bytes=$peak exit=$($process.ExitCode)"
    if ($process.ExitCode -ne 0) { throw "Range probe $tag failed. See $err." }
}

$quotedCorpus = '"{0}"' -f $corpus
Invoke-RangeProbe prepare @('prepare', $quotedCorpus)
foreach ($pass in 1..3) {
    foreach ($workers in 1,4) {
        foreach ($mode in 'raw','loose') {
            Invoke-RangeProbe "$pass-$mode-$workers" @($mode, $quotedCorpus, $workers)
        }
    }
}
Invoke-RangeProbe repack @('repack', $quotedCorpus)
```

Use a new corpus directory. Run the one-change repack last. It writes an
overlay that changes one resource and checks the previous mounted snapshot,
the new published snapshot, and the loose override against the expected
bytes. To run the original comparison again, prepare a fresh corpus.

Each reader process times opening its mount and preparing the request plan
on its main thread. It then issues all distinct reads once to warm the
backend and OS caches and verifies exact bytes and payload counts for 34
representative reads. Worker launch is reported separately as main-thread
wall time. The timed part starts before launching workers and ends after they
join. Per-request latencies are nearest-rank quantiles of synchronous reads.
Throughput counts returned bytes over timed wall time. Peak working set is the
largest Windows process peak observed by a parent polling with a 5 ms sleep,
including warmup and reporting. The read-byte counter covers VFS payload
I/O. The reported main-thread timings describe this standalone process.

Measured 2026-11-19 with an AMD Ryzen 7 5800X3D (8 cores, 16 logical
processors), 34,278,273,024 bytes of usable RAM, Windows 10 Pro for Workstations
build 19045, and an NTFS volume on a SATA Samsung SSD 870 EVO 4 TB. Rust
1.99.1 release build. The corpus was generated and published on the same
machine. The cache was left intact and each process ran the warmup described
above. The Windows session was shared. A package test run overlapped the second
pass.

The table uses the median of three runs for timings and throughput, the full
three-run throughput range, and the largest peak working set.

| Backend | Workers | Mount µs | p50 µs | p95 µs | p99 µs | Payload bytes read | MiB/s (range) | Peak working set bytes |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Raw | 1 | 3,904.8 | 79.5 | 111.6 | 144.1 | 3,221,225,472 | 199.2 (194.8–210.3) | 8,187,904 |
| Loose | 1 | 92.5 | 103.9 | 126.8 | 168.3 | 536,870,912 | 145.6 (142.6–145.6) | 5,861,376 |
| Raw | 4 | 4,270.6 | 84.2 | 138.6 | 184.9 | 3,221,225,472 | 702.7 (690.0–731.6) | 9,437,184 |
| Loose | 4 | 92.0 | 121.8 | 191.4 | 243.9 | 536,870,912 | 468.6 (458.6–478.7) | 6,004,736 |

Across these runs, main-thread plan construction took 568.6–762.3 µs, and
launch took 34.2–81.1 µs. Loose mount startup is a root check. Raw mount
startup also loads and verifies the catalog. The packed backend read 128 KiB
for each 24 KiB straddling request and 64 KiB for each 8 KiB contained request,
for 6× total payload read amplification. Packed useful-byte throughput was
1.37× loose with one worker and 1.50× with four workers. The warm synthetic
measurements cover VFS costs. World startup, frame-critical work and device I/O
require measurements in their respective workloads.

| Raw publication | Wall ms | Reused entries | Written entries | Written payload bytes | New shards | Peak working set bytes |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| First publish | 3,220.951 | 0 | 4,096 | 805,306,368 | 49 | 6,713,344 |
| No change | 1,407.131 | 4,096 | 0 | 0 | 0 | Included in first publish process |
| One changed resource | 1,534.284 | 4,095 | 1 | 196,608 | 1 | 8,372,224 |

Local evidence is under `artifacts/range-probe-20261119/`. See `run.txt` for
the combined log, `run.ps1` for the executed commands, and the per-process
logs for each range's byte counts and latency distribution quantiles. The
generated corpus is in `local-data/range-probe-20261119/`.
