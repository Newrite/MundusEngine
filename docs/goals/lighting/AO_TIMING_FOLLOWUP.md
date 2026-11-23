# Native depth VBAO timing

The 960 × 720 and 3440 × 1440 quality replays passed at `83fa808`. The 3440 × 1440 Coastal inclusive cost remains unresolved at the existing 0.45 ms p95 limit. Its measured p95 was 0.58726 ms in enabled-first order and 0.68045 ms in enabled-last order. The p95 range with the repeat-spread guard was 0.32307–1.28461 ms. [Depth-normal cost report](../../../artifacts/lighting/integration-base/release-83fa808055c1bfd87acfd10f99cf2af93b32d1ce/depth-vbao-mirror-261123-104710-067/ao-cost/ao-depth-normals-report.json)

Depth geometry removes the AO-owned normal attachment. The earlier in-submission control measured forward and deferred normal-prepass increments of 0.24013 and 0.22323 ms p50 when summed per order. Median dedicated VBAO increased from 0.22016 to 0.26214 ms with depth geometry. Evaluate accounts for 0.00512 ms and native-resolution reconstruction for 0.03686 ms of the change at the median. Median inclusive cost fell from 0.51610/0.49152 to 0.30310/0.31693 ms across the two captures. The captures exercised different GPU workloads and cannot establish a cross-build production frame delta. [Normal-prepass and combined shading report](../../../artifacts/lighting/integration-base/release-495b67e1ba9be2152a36c01e346319ac1f9bf719/quality-261123-071305-516/ao-inclusive/ao-inclusive-report.json)

## Archived pass rows

```powershell
$root = 'F:/MundusEngine'
$base = Join-Path $root 'artifacts/lighting/integration-base'
$prior = "$base/release-495b67e1ba9be2152a36c01e346319ac1f9bf719/quality-261123-071305-516/ao-inclusive/ao-inclusive-report.json"
$depth = "$base/release-83fa808055c1bfd87acfd10f99cf2af93b32d1ce/depth-vbao-mirror-261123-104710-067/ao-cost/ao-depth-normals-report.json"
python -B tools/analyze_vbao_timing.py $prior $depth
```

The diagnostic uses every row accepted by each archived reducer and preserves both physical replay orders. The four incomplete records in each run are reported by the original reducers. Slot times inherit the confirmed recorder frame and must lie inside its graph bounds. Both runs use the same pinned 32-second stationary hold and AutoVsync configuration. The 133 earlier rows have a 226 ms median graph duration because they include four additional deferred prepass copies and replays at about 38 ms each. The 410 depth-normal rows have a 74 ms median graph duration. Median gaps between consecutive accepted graph boundaries were 0.795 and 0.799 ms. The archive captures engine timings without physical present events. The configured AutoVsync setting resolves to a FIFO-family mode on this renderer. These rows establish neither display scheduling nor driver preemption.

| Observation | Earlier enabled first / last | Depth enabled first / last |
| --- | ---: | ---: |
| Rows | 67 / 66 | 205 / 205 |
| Ordinary opaque p95, ms | 1.65069 / 1.65171 | 2.18112 / 2.01523 |
| Ordinary opaque above 1.70 ms | 0 / 0 | 92 / 48 |
| Opaque replay repeat above 0.10 ms | 1 / 1 | 128 / 159 |
| Inclusive AO above 0.45 ms | 66 / 65 | 28 / 46 |

The 1.70 and 0.10 ms cutoffs describe tails. They do not select rows for the cost calculation. Of the 74 depth rows above budget, 41 had ordinary opaque below 1.70 ms. Slow draws occur in every opaque replay slot and in either shader permutation. For example, row 445 has enabled replays of 2.728/2.772 ms, compiled-off replays of 1.805/1.795 ms and an ordinary opaque pass of 2.470 ms. Row 253 instead has a compiled-off opaque repeat at 1.978 ms and its second at 1.614 ms, with both enabled draws at 1.640 ms. Slow intervals also occur in deferred shading, attachment copies, tonemapping and DLAA. The GPU pass durations have an observed step of 1,024 ticks at a reported conversion of 1 ns per tick in both runs. These timestamps do not measure SM clock frequency.

Each opaque and transparent arm replays the same prepared draw order from the phase, with its color and depth seeded from the production inputs. The direct draw receipt checks original pipeline ordering and issued draw arguments inside each frame. The one-shot startup receipts report 39 earlier opaque draws and 19 in the depth run. Those receipts do not compare steady cross-build draw populations. Deferred shading repeats a fullscreen triangle over the same G-buffer and restores the production result on its final draw.

The old replay ties ABBA/BAAB to frame parity. Pinned Bevy 0.20.1 DLAA passes the same extracted frame number to `dlss_wgpu 6.0.0`, which selects one of eight Halton jitter positions at native resolution. The two orders therefore see disjoint jitter phases across frames. Both arms within each submission share the same jitter. Ordinary DLAA p50 differs by about 0.075 ms across those order populations in both releases.

## Jitter-balanced replay control

Use a release containing the opt-in control, the original 3440 × 1440 Low/Half config, and the fixed Coastal mounts. Use the tools from the same source checkout as the release.

```powershell
$artifacts = 'F:/MundusEngine/artifacts'
$config = "$artifacts/lighting/ao-contact/budget-alternating-b074949/half.json"
$fixed = "$artifacts/rtgi-120/fixed-c3-placement-proof/inputs.json"
$pin = '<pinned release>/binary.json'
$run = '<new evidence directory>/ao-depth-replay-control'
& tools/run_contact_trace_probe.ps1 -DepthNormals -AoReplayControl -BinaryPin $pin -Config $config -FixedInputs $fixed -Evidence $run -CheckOnly
& tools/run_contact_trace_probe.ps1 -DepthNormals -AoReplayControl -BinaryPin $pin -Config $config -FixedInputs $fixed -Evidence $run
```

The control interleaves six assignments on each jitter phase. Every submission has four replay draws in each phase. The paired assignment uses the actual enabled and compiled-off shaders. Both other assignments use one actual shader in all four replay slots and retain the logical ABBA/BAAB slot labels. Both opaque and transparent coverage receipts carry the actual view's two jitter float bit patterns within the existing last seed span. The same prepared phases, attachment copies, timestamps and production draws run at their original boundaries. No shader source changes.

The reducer verifies the assignment from the extracted app frame and the two jitter receipts against the native eight-phase sequence. It requires at least four rows in each treatment/order cell per jitter phase, with at most two rows of difference between any of the six cells on that phase. It also retains the original minimum number of rows per paired order. A complete row with invalid control receipts fails the capture. All accepted paired rows enter the original 0.45 ms p95 decision and repeat-spread guard. Placebo results retain every accepted row and provide separate signed and absolute p95 readings. The report is `ao-depth-normals-control-report.json`.

- If both same-shader controls reproduce wide repeats or large signed tails, the replay and platform can generate the spread without changing shader mode. The paired result remains subject to the full p95 guard.
- If the placebos are tight but the mixed contrast is wide across balanced jitter phases, inspect pipeline or attachment transition effects on the mixed sequence at the existing capture boundary.
- If elapsed GPU spans stay broad in the ordinary opaque pass and same-shader controls, correlate the same queue/time windows with a desktop GPU scheduling trace and SM clock telemetry. Shared interruptions across draw and copy intervals would support platform contention. A repeatable slot effect with stable clocks and no interruptions would instead point toward replay seeding, resource transitions or raster state.

The engine archive supports the cross-phase measurements above. A native release and capture are needed for the new control.
