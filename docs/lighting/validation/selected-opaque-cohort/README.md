# Coastal primary C3 oak cohort

The stock A1 capture at `1e8fa2f6`, flight/app 424, identifies 28 unique opaque groups on four packed page shards. Each selected stock draw uses valley-oak-trunk L1 with 816 indices per instance. The per-page join compares the packed ordered transforms, material and current mesh tier to the physical stock roster. The two singleton oaks continue through stock.

| Cell, shard 0 | Physical groups | Instances | Indexed references |
| --- | ---: | ---: | ---: |
| 34,18 | 8 | 314 | 256,224 |
| 34,19 | 6 | 303 | 247,248 |
| 35,18 | 8 | 317 | 258,672 |
| 35,19 | 6 | 311 | 253,776 |
| Total | 28 | 1,245 | 1,015,920 |

At the recorded 6.076171875 m texel pitch, the four sets of expanded page bounds project to tile coordinates (−2,4) and (−2,5). The two padded D32 tiles occupy 143,648 bytes. The consumer also charges the arena, producer, staging and resolve allocations. The measured stock work is a retirement ceiling. Whether this source supplies exclusive depth and saves time requires native capture.

## Composed binary

Run these commands in PowerShell from the worktree. Use fresh output paths for each run and a separately built binary pin for this code or its exact integration.

```powershell
$proof = "docs/lighting/validation/selected-opaque-cohort"
$recovery = "F:/MundusEngine/artifacts/lighting/recovery"
$native = "$recovery/selected-oak-cohort/native"
$quiet = "$recovery/selected-oak-cohort/quiet"
$pin = "path/to/composed/binary.json"

python "$proof/capture.py" $recovery stock "$native/A1" --run-pin $pin
python "$proof/capture.py" $recovery replace "$native/B" --run-pin $pin
python "$proof/capture.py" $recovery stock "$native/A2" --run-pin $pin
python "$proof/capture.py" $recovery revoke "$native/R" --revoke-after 64 --run-pin $pin
python "$proof/verify.py" $recovery $native

python "$proof/capture.py" $recovery stock "$quiet/A1" --quiet --run-pin $pin
python "$proof/capture.py" $recovery replace "$quiet/B1" --quiet --run-pin $pin
python "$proof/capture.py" $recovery replace "$quiet/B2" --quiet --run-pin $pin
python "$proof/capture.py" $recovery stock "$quiet/A2" --quiet --run-pin $pin
python "$proof/verify.py" $recovery $quiet --quiet
```

Omit `--run-pin` to prepare and inspect a launch without starting a renderer. The stock arm preserves the GPU partition and disables cohort warm-up. The optional `warm-stock` arm observes the group and builds the private atlas with omission disabled. It separates preparation costs from the combined seeded shadow pass. The quiet reducer checks the same stationary 6–14 s window across all arms and reports p50/p95/p99. The primary C3 bucket includes seed, resolve and residual draws. The CPU time intervals include elapsed waits. Also inspect staged producer timestamps, charging retries, upload/fence peaks and the elapsed time to first admission before claiming route-wide savings.

## Current stock and seed depth decomposition

The optical stock arm records the normal A layer and replays its prepared phase twice into a scratch D32 attachment. The first replay includes just the 28 authenticated opaque stock draws. The second includes every other prepared item. The replacement arm records the normal B layer and replays its already queue-committed resolve into a cleared scratch attachment, using its actual pipeline, bind group, tile count and exact covered entities. Each private pass uses the primary camera encoder and carries a named hardware timestamp.

Use a release pin built from this diagnostic or its exact integration. Run both arms serially from this worktree with fresh output directories.

```powershell
$proof = "docs/lighting/validation/selected-opaque-cohort"
$recovery = "F:/MundusEngine/artifacts/lighting/recovery"
$split = "$recovery/selected-oak-cohort/current-composed-partition"
$pin = "path/to/current-diagnostic/binary.json"
python "$proof/capture.py" $recovery stock "$split/A" --cohort-partition --run-pin $pin
python "$proof/capture.py" $recovery replace "$split/B" --cohort-partition --run-pin $pin
python "$proof/current_partition.py" $recovery $split
```

The switch sets `MUNDUS_C3_COHORT_PARTITION` to the capture's copy of `west-oak.json`. It requires the existing `MUNDUS_C3_DEPTH_PROBE` and `MUNDUS_C3_VALLEY_STILL_PNG` held-primary capture. Omitting `--run-pin` writes the configuration and launch receipt without starting the viewer.

The reducer joins the frame, physical primary view, submission, clip matrix, authored pose digests, resolved geometry and direct command counts. It requires exact reconstruction of A as the per-texel reverse-Z maximum of cohort and residual, at least one strictly exclusive cohort texel, and exact reconstruction of B from seed and residual. It reports the five depths at the four mismatched coordinates observed on `09eb7372` and counts new differences outside them. The independent strict A/B optical result remains an explicit field. These replays add GPU work and are unsuitable for timing comparisons.
