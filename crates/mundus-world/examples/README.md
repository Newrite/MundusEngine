# World probes and original corpora

Run a named example from the workspace root with `cargo run --locked -p mundus-world --example NAME -- ARGUMENTS`. Use release builds for timed work and fresh output directories for generators.

Coastal Highlands and Exterior Stress emit the ordinary Records KDL package with the world header. They accept `--previous-records <package.kdl>` when rebuilding into a new directory. The supplied package preserves previously issued keys and its high-water mark. Fresh datasets allocate in stable semantic order. Individual definitions retain their own override keys when they share meshes or texture backing.

| Example | Purpose |
| --- | --- |
| [terrain_corpus](terrain_corpus.rs) | Generates a regular terrain grid of the requested dimensions for cooker and flight runs. |
| [streaming_stress_corpus](streaming_stress_corpus.rs) | Generates adjustable synthetic exterior terrain, placements, portals, and streamed resources. |
| [authoring_residency_corpus](authoring_residency_corpus.rs) | Generates independently editable spaces to test scene activation and eviction. |
| [coastal_highlands](coastal_highlands.rs) | Builds the authored Coastal scene with its source asset library and cooker, or a classification overlay. |
| [placement_page_probe](placement_page_probe.rs) | Compares near and full placement reads, or checks scene equivalence, for packed and loose mounts. |
| [placement_lookup_probe](placement_lookup_probe.rs) | Checks stable ID lookup against effective pages and measures reader costs on prepared packed authority. |
| [check_ray_albedo](check_ray_albedo.rs) | Samples original packed mesh and texture bytes for captured ray-triangle albedo checks. |

## Stable placement ID lookup

To replay the accepted Game probe against a newly built Viewer, use
[check_placement_lookup.py](../../../tools/bench/check_placement_lookup.py).
It compares the archived Coastal stock, modified, withdrawn, denied and
unindexed cases with the current binary while checking that lookups request
no room residency. Use a fresh output directory.

```powershell
python -B tools/bench/check_placement_lookup.py --viewer target/release/mundus-viewer.exe --output artifacts/placement-lookup-regression
```

Build the probe and finish compilation before collecting samples.

```powershell
cargo build --locked --release -j 2 -p mundus-world --example placement_lookup_probe
```

Pass a packed world and its ordered overlays. The probe selects the spawn
space with the packed placement startup policy. Use a fresh cache directory
and preserve the three JSON outputs with the mount catalogue digests. The
example below reuses the archived original Coastal runtime mounts.

```powershell
$history = Get-Content -Raw 'artifacts/windows-packed-io/raw/warm-candidate-original/launch.json' | ConvertFrom-Json
$mounts = for ($offset = 1; $history.viewer_argv[$offset] -eq '--pack'; $offset += 2) {
    $history.viewer_argv[$offset + 1]
}
$out = 'artifacts/placement-lookup-run'
if (Test-Path -LiteralPath $out) { throw 'Use a fresh output directory' }
New-Item -ItemType Directory -Path $out | Out-Null
$probe = 'target/release/examples/placement_lookup_probe.exe'
& $probe oracle "$out/cache" "$out/oracle.json" @mounts | Set-Content -Encoding utf8 "$out/oracle-preparation.json"
if ($LASTEXITCODE) { throw 'Oracle failed' }
& $probe baseline "$out/cache" "$out/oracle.json" @mounts | Set-Content -Encoding utf8 "$out/baseline.json"
if ($LASTEXITCODE) { throw 'Baseline failed' }
& $probe measure "$out/cache" "$out/oracle.json" @mounts | Set-Content -Encoding utf8 "$out/measure.json"
if ($LASTEXITCODE) { throw 'Lookup measurement failed' }
```

The oracle independently enumerates every effective page and checks the
placement count and uniqueness. It records full expected placements for up
to 256 IDs, using distinct locator buckets and effective pages and starting
with multi-page cells. Keep this enumeration outside the timed processes.
Each measured process performs a first lookup followed immediately by the
same lookup for each sampled ID. These are first-touch and repeat reads at
the probe level. The OS file cache can be warm from preparation or a prior
process. VFS-byte counts describe checked payload reads. Report the OS
cache state as uncontrolled.

Compare the baseline and measure arms of private resolution on the same
prepared cache. Report their live-heap difference and phase peaks, with the
lookup metadata stage measured separately. The allocation meter counts
requested Rust heap sizes and excludes allocator overhead, the OS cache,
and memory temporarily used inside an allocator realloc. Each query reports
its peak over live bytes at dispatch, read grants, verified bytes and
elapsed time. The probe invokes the production reader serially and bypasses
viewer scheduling, so its timings exclude queue wait and publish time.
