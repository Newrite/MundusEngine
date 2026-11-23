> Packaging note: this is the detailed source audit. Consolidated branch inventory and patch-equivalence receipts are in `../evidence/branches/`; full raw GitHub API responses and private source snapshots are not duplicated in this package. GitHub permalinks identify the original evidence.

# MundusEngine branch and merge audit

## Verdict

The retained GitHub branch list substantially overstates the integration backlog. At pinned main `ce24733baeac026934d1059a3d538e6c616e4ed1`, **32 observed branch refs resolve to two identical main aliases, 19 refs whose changes are already integrated under other SHAs, ten genuinely unintegrated experiment refs, and one deliberately rejected parallel-skin experiment**.

A global “must first make the entire scene reach 120 FPS” gate is not appropriate for the user's current request. The decisions below concern correctness and the CPU/GPU budget of shadows, direct lighting, GI, reflections and volumetrics. Whole-frame/PresentMon observations are context for causality and regressions, not a requirement that every independent subsystem solve the entire scene.

The current C3 implementation has resolved the earlier registered-draw compatibility objection and has positive measured evidence. It is reasonable to integrate a reviewed, opt-in C3 slice now while retaining a narrower default-on gate. By contrast, useful lighting at a moving RTGI receiver and native planar-water correctness are still unproven, so those are real feature-completion gaps.

No remote mutation, merge, PR creation, or branch deletion was performed. This is a source/history/evidence audit; the Windows/RTX native experiments were not rerun in this environment.

## 1. What the history actually says

The GitHub comparison API reports `main` and `goal/engine-foundation` as identical. Every other observed ref is **diverged**, not an ancestor and not simply ahead. That graph fact alone does not establish that its changes are missing: this repository has integrated many patches by replaying commits under new SHAs.

I fetched all 472 commits reachable from pinned main, compared original branch commits with candidate integrations, and computed stable Git patch IDs from the returned per-file patches. All **33 original-to-main comparisons across 17 historical work branches matched**. The three binary files without API patch text in `work/texture-data` also have identical Git blob SHAs. These are verified equivalent patches, not just matching commit subjects.

Two codex branches also have exact patch equivalence:

| Retained ref | Original SHA | Main integration | Stable patch ID |
|---|---|---|---|
| `codex/viewer-global-allocator` | `ed6ea4da6dfdb4fcbcc6af3c9b4cc24068f45cc1` | `89a6dfd5e48ce52c1feb57753a7c2a82e3a56a98` | `ef48294df68dbbd74c0c6fc76d1a884536245f53` |
| `codex/sun-horizon-batch` | `e05b526d5bcb1ee2ca9d9624bee66dab75577a0f` | `ae5e81f1e5f2bdc9cb8053d8e20cbb3206f36cd1` | `ce1d4bd2558b9714e3b1d80ae5d8b0df4b35f10b` |

The latter main commit explicitly identifies the original cherry-pick. Allocator's current Cargo feature and declaration remain present on main.

### The experimental stack shares a large common base

For the major active codex experiments the common main ancestor is `616924e6e558f13c13badca7173a83781fc65eec`. **All 16 commits from that ancestor to current main change documentation only:** `STATE.md` and `BOUNDED_GI_AND_REFLECTIONS.md`. Thus main records evidence from newer code without integrating that code.

`c190048` is an ancestor of `f425b6e`. `f425b6e` is the shared renderer/RTGI stack underlying C3 and the other current experiments. C3 continues through camera profiles and fixed-depth proof to `1a8ffc6`; it does **not** include the combined-pregraph leaves. Combined-pregraph, individual CPU candidates, and receiver-first fork from `a0a02c8`; deferred-oak fixture forks from `52b2c31`. The original retained-field/adaptive commits also appear under equivalent SHAs inside the combined stack.

Consequently, “33 C3 commits plus 31 pregraph commits plus 23 RTGI commits” would count much of the same work several times. Conversely, blindly merging the entire C3 branch would integrate **67 changed files** and more than the late-binding change named by that branch.

Evidence: [main's documentation-only range](https://github.com/Newrite/MundusEngine/compare/616924e6e558f13c13badca7173a83781fc65eec...ce24733baeac026934d1059a3d538e6c616e4ed1), [C3 comparison](https://github.com/Newrite/MundusEngine/compare/ce24733baeac026934d1059a3d538e6c616e4ed1...1a8ffc6b27d76a9a6ec455bcd4f0691fd5cd1c87). Machine-readable responses: `compares.json`, `main-since-common.json`, `c3-compare-raw.json`, and `equivalence-results.json` in this directory.

## 2. Current codex branches

“Ahead/behind” is the Git commit-graph count relative to pinned main, **not** a count of unintegrated feature patches. “Merge” below is a recommendation for a reviewed change; it does not assert a merge was executed.

| Branch | Head | Ahead / behind main | Content integration and defaults | Recommendation |
|---|---|---:|---|---|
| `codex/c3-paired-pipeline-at-draw` | `1a8ffc6b27d7` | 33 / 16 | Real unintegrated stack; 67 changed files, includes RTGI-combined and proof tooling. `paired_mask_indices` unset; `paired_mask_pipeline_at_draw=false`. | MERGE the reviewed narrow C3 slice as opt-in; keep default promotion behind moving-camera and same-build original-geometry comparisons. |
| `codex/combined-pregraph-candidates` | `6d1dabce4b80` | 31 / 16 | Real unintegrated stack; last two commits combine both CPU candidates. `reuse_changed_visible=false`; `reuse_identical_mesh_transforms=false`. | KEEP EXPERIMENTAL for default activation. Optional integration can be reviewed separately; do not claim a demonstrated latency win. |
| `codex/deferred-paired-oak-fixture` | `5b0672c80c10` | 28 / 16 | Real unintegrated fixture and shader specialization, not a completed production optimization. Explicit example/fixture; stock deferred path remains the comparison. | KEEP EXPERIMENTAL: Rust compilation plus native color/depth/normal/motion parity remain open in latest recorded evidence. |
| `codex/identical-previous-mesh-transform` | `62a0ad32f1be` | 30 / 16 | Real original CPU leaf; equivalent candidate is combined-pregraph leaf `6d1dabc`, not main. `reuse_identical_mesh_transforms=false`. | KEEP DEFAULT OFF; consolidate with combined-pregraph rather than merge twice. No known correctness failure found, but timing benefit unproven. |
| `codex/irradiance-owner-snapshot` | `c19004855fb0` | 17 / 16 | Real unintegrated owner-snapshot fix; already ancestor of RTGI-combined and C3. `ray_irradiance.grass_owner_snapshot=false`. | MERGE targeted opt-in correctness fix with the reviewed RTGI base. Its success does not establish useful moving GI. |
| `codex/receiver-first-irradiance` | `d975eb050bea` | 30 / 16 | Real unintegrated diagnostic/order experiment; full atlas publication unchanged. `receiver_stencil_probe=None`; requires a depth receiver. | KEEP EXPERIMENTAL as lighting feature. Diagnostics can integrate; do not enable early public binding to the atlas still being written. |
| `codex/retained-receiver-linear-hdr` | `5fe61268f0bd` | 4 / 16 | Real separate retained-field/adaptive/HDR-diagnostic branch; retention/adaptive equivalents also in combined stack. Adaptive=false; paired HDR readback explicitly requested. | MERGE useful diagnostic/lifetime work only as reviewed slices; KEEP moving-GI acceptance open until same-generation lit-inside HDR evidence. |
| `codex/reuse-changed-visible` | `c45844c5f9d2` | 30 / 16 | Real original CPU leaf; equivalent candidate cherry-picked as `63370fa` into combined-pregraph. `reuse_changed_visible=false`. | KEEP DEFAULT OFF; consolidate with combined-pregraph. Need repeatable affected CPU-phase gain, not whole-scene 120 FPS. |
| `codex/rtgi-combined-optimizations` | `f425b6e8220f` | 23 / 16 | Real common experimental stack: terrain Hi-Z, lifetime, adaptive, snapshot, prewarm, MDI/bulk and paired C3. New adaptive/prewarm/snapshot/MDI/bulk switches default false; terrain Hi-Z needs explicit budget/seed. | SPLIT/CONSOLIDATE reviewed opt-in renderer slices now; KEEP claim of useful continuous RTGI and default combined profile experimental. |
| `codex/sun-horizon-batch` | `e05b526d5bcb` | 1 / 38 | Already integrated as `ae5e81f1e5f2`; exact stable patch-ID match. Explicit cooker command; source certificates remain conservative. | ALREADY IN MAIN; no merge gate remains for this branch. |
| `codex/viewer-global-allocator` | `ed6ea4da6dfd` | 1 / 107 | Already integrated as `89a6dfd5e48c`; exact stable patch-ID match. Compile feature `allocator-mimalloc`, absent by default. | ALREADY IN MAIN; REJECT making mimalloc the default for the measured profile (higher RAM, no presentation gain). |
| `codex/water-planar-comparison` | `fbede274e4ef` | 3 / 51 | Real independent example plus PBR/water support; no viewer production activation. `screen_reflections=false`; planar receiver/capture components explicit; Coastal does not enable planar. | KEEP EXPERIMENTAL pending native current-frame/fallback image proof and measured reflection-only cost. |


## 3. C3: the old blocker is obsolete; default-on still needs a bounded comparison

The earlier `f8db167` prototype replaced the command wrapper and broke lookup of the registered `DrawPrepass<DrawShadowMesh>` type. The latest `1a8ffc6` deliberately preserves that registration and `SetItemPipeline`'s readiness requirement, deferring a compatible pipeline only in the certified direct C3 pass. Raw wgpu access, immediates and private packages flush/disarm the deferred state. The latest recorded release and nine targeted Rust tests passed. The obsolete intermediate-prototype issue must not be used as a reason to keep the current implementation blocked.

The fixed native proof shows both modes have 45,042 casters, 32,964 draws including 3,820 paired draws, and all 4,194,304 D32 words identical. Physical binds fall from 7,645 to seven. Command/caster ordering fingerprints differ even between A/A control runs, so requiring identical cross-process numeric ordering would add a gate that the unchanged control cannot satisfy. The appropriate comparisons are supported effective draw identity/workload, geometry/depth, and pipeline lifetime correctness.

The ordinary reverse-order pairs on the same release and same paired L1 geometry show:

| Measure, ms p95 | A→B control → deferred binding | B→A control → deferred binding |
|---|---:|---:|
| CPU graph submission | 18.62 → 14.45 | 17.67 → 15.06 |
| Full GPU graph | 41.27 → 39.09 | 41.00 → 40.00 |
| Physical display interval | 58.34 → 50.03 | 58.34 → 50.02 |

The separately instrumented C3 p50/p95 moves **11.82/12.32 → 11.49/11.89 ms**. That modest direct pass improvement is distinct from the larger CPU submission improvement. Neither is evidence that C3 is now inexpensive enough for a small shadow budget.

The comparison's scope matters: **both A and B already use paired geometry**. Earlier paired-vs-original-geometry results increased CPU submit cost. The new late-binding result plausibly fixes that mechanism, but only a same-release original-geometry vs paired+late-binding comparison establishes the net gain over the real baseline.

Recommended remaining default-on gate:

1. One same-release three-way comparison: original indices/stock binding; paired indices/stock binding; paired indices/deferred binding.
2. A standing view plus a moving camera/turn with actual paired L1 use, owner/LOD/fallback changes, unchanged caster coverage and depth/visible parity.
3. C3 GPU p50/p95 and the CPU encoding contribution, compared with the agreed **shadow subsystem budget**. Full-frame timing helps detect regressions; the entire scene need not reach 120 FPS.

This is a finite validation task. It should not prevent integrating the reviewed opt-in implementation, and it should not expand into unrelated startup, RAM, terrain-streaming or whole-scene acceptance.

Evidence: [latest C3 result in STATE](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/docs/goals/tamriel/STATE.md#L11165-L11218); supplied `shadow-c3/native-proof.json`, `native-proof-control-repeat.json`, `native-ordinary-ab.json`, `native-ordinary-ba.json`, `native-passes-ba.json`. The main shadow audit should determine any remaining code-level integration issue.

## 4. Combined RTGI: renderer improvement and useful GI are separate claims

The combined `f425b6e` profile is a real tested build, not a hypothetical branch. Recorded validation includes 272 viewer tests, strict release Clippy, formatting, matching source/executable/packs and a native 19.584 km sweep.

With equal weighting of common foreground 64 m route bins, reference→combined gives CPU command encoding p95 **37.68→28.74 ms**, Render **59.20→49.93 ms**, GPU **37.79→37.01 ms**, and PresentMon **58.34→50.01 ms**. This is positive evidence for the combined renderer/profile. It is one accepted common comparison, so it does not isolate each flag or establish repeatability of every delta.

It does not demonstrate useful moving GI. The combined audit reports 170 GPU results, **41 black-field bindings with receiver inside**, and **20 lit-field bindings with receiver outside**. Same-owner false `ChangedOwner` revocations disappear, which is a concrete correctness improvement, but the desired lit field did not coincide with the sampled moving receiver.

The narrower owner-snapshot experiment is consistent with this: same-owner `ChangedOwner` goes from 76 to zero, while all 17 lit bindings occur after the receiver is outside the field. Prewarm records real work (305 requests, 100 ready exclusive pages, 128 promotions) without increasing lit-inside results on this route.

These observations justify integrating the targeted snapshot correction and reviewed opt-in renderer improvements. They also justify keeping the **continuous-GI acceptance** open. Do not call a lack of useful light merely an FPS issue, and do not reject the renderer improvement because GI as a feature is incomplete.

The next GI gate should prove, on the same generation and current view/geometry state:

- A nonzero indirect-light contribution on a visible receiver while it is inside the field.
- Native pre-tonemap HDR difference against the indirect-off control, with an outside-field negative control.
- Coverage duration/percentage during movement and a GI CPU/GPU cost distribution, including actual dispatch overruns and end-to-end latency.

The default `gpu_budget_us=300` is scheduling intent, not a demonstrated hard GPU ceiling. The source/docs explicitly acknowledge nearby terrain jobs measured 260 and 776 μs even with timing reuse. A budget claim must use actual submitted work and latency.

Relevant source defaults in `rtgi/mod.rs` are `adaptive_trace_batches=false`, `prewarm_successor_pages=false`, `grass_owner_snapshot=false`. The outer `ray_irradiance` object is absent by default. Some shared-stack changes, such as retained-field lifetime within selected RTGI and DLAA cut reset within selected DLAA, are behavior changes rather than disabled flags; integration review must account for those too.

Evidence: [owner results and combined profile](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/docs/goals/tamriel/STATE.md#L10503-L10630); [combined source settings](https://github.com/Newrite/MundusEngine/blob/f425b6e8220fd94b3db5e2405903062149a0c12e/crates/mundus-viewer/src/rtgi/mod.rs#L39-L80); supplied `traversal/native-summary-261122.json`.

### Receiver-first and retained HDR are not finished early-light publication

`d975eb0` prioritizes and reads back the measured trilinear support stencil. The new `receiver_stencil_probe` is optional and requires a depth receiver; the trace shader changes probe order, not shading/material coverage. A CPU replay verified 192 RGBA16F texels, but native timing and GPU equality were still pending in the latest record.

Crucially, the branch **does not implement safe partial-atlas publication**. Remaining probes write the same atlas raster would sample. Early binding it would expose unfinished data. The documented next step—private work atlas, a public texture with a current owner certificate, separate intermediate and full readiness—is a real synchronization/publication design requirement, not bureaucracy. Merge diagnostics if useful; do not present this as completed early GI.

`5fe6126` adds retained-field anchor joins and paired linear-HDR readback. The pinned build and CPU/shader checks exist; the recorded native color/GPU-delay proof was not captured. It is instrumentation and lifetime work awaiting the direct receiver proof, not evidence that that proof has passed.

Evidence: [retained HDR status](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/docs/goals/tamriel/STATE.md#L9740-L9820); [receiver-first limitation](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/docs/goals/tamriel/STATE.md#L11151-L11162); leaf commit `d975eb0` downloaded as `leaf-d975eb0.json`.

## 5. CPU pregraph candidates: real eliminated work, unproven latency benefit

Source inspection confirms two bounded mechanisms. Changed-visible reuse caches the ordered intersection by retained view plus visibility/dirty change ticks; copied visibility resets the cache, same-frame mutation falls back to live iteration, pending queues remain per consumer, and frame preparation clears the cache. The transform candidate compares all 12 matrix float words and uses the existing “same current transform” sentinel only for identical occupied slots, while replacing all other current uniform fields. Its focused tests cover signed zero, NaN payloads, changed transforms, LOD replacement, and recycled slots.

These are credible optimizations. They are also broad enough in the Bevy preparation path that an off switch does not eliminate all integration review: common iteration/update functions were refactored.

The one-release four-profile measurement eliminates exactly 22,288 previous-matrix writes of 48 bytes per valley turn. Both changes together reduce Queue by 1.43 and 1.96 ms, while the complete pregraph intervals shift only **107.81→107.73** and **100.49→98.24 ms**. One run per mode does not establish repeatability. Physical-display tails do not improve consistently and steady GPU tails are worse in the recorded matrix; these results are not enough to attribute harm to the CPU edits either.

Recommendation: keep default switches off and consolidate the two original refs into the combined branch to avoid duplicate integration. If these changes are pursued, require repeated affected CPU-phase measurements and current correctness controls. Do not require the unrelated shadow/GI/reflection system to reach 120 FPS, and do not make these CPU candidates a prerequisite for C3.

Evidence: [four-mode result](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/docs/goals/tamriel/STATE.md#L11062-L11132), `leaf-c45844c.json`, `leaf-62a0ad3.json`, supplied `camera/cpu-candidates/comparison-261123.json`.

## 6. Water and paired deferred fixture have real native correctness gaps

Water `fbede27` adds an explicit standalone comparison example and optional opaque/planar support in the Bevy forks. The water material `screen_reflections` defaults false. No Coastal production planar activation is present. The test plan covers IBL, SSR+IBL, planar+IBL, offscreen markers, blocker, below-plane exclusion, skipped capture, stale/incorrect target and recovery.

Recorded Cargo check, one release geometry test and eight ShaderCache/Naga specializations are valuable. They cannot replace the **18 native image pairs and GPU-time measurement**, all pending in the latest status. A mirror-camera projection test does not establish that the native renderer publishes the right current HDR image or performs fallback correctly. Keep production activation experimental until those controls pass. Then use reflection-only GPU/CPU cost at the required resolution and update cadence; there is no need to make the entire scene 120 FPS to accept one reflection path.

The deferred-oak fixture `5b0672c` has shader parse and negative image-comparator control, but the latest status says Rust compilation and native color/D32/normal/motion equality had not been established. This is a valid blocker to presenting paired deferred rendering as ready. Its fixture can be developed independently of the already measured C3 shadow variant.

Evidence: [water comparison](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/docs/goals/tamriel/STATE.md#L9931-L9942); [deferred fixture](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/docs/goals/tamriel/STATE.md#L11134-L11139); complete water branch file list in `codex__water-planar-comparison.json`.

## 7. Already integrated allocator and sun-horizon work

The allocator is available in main as an optional Cargo feature. On the measured 3440×1440 Vulkan profile, two runs per allocator produce about the same PresentMon p50/p95/p99 (41.66/75.00/91.66 ms). Mimalloc's private bytes are 2672.0/2676.5 MiB versus System 2233.8/2234.9 MiB; working-set peaks rise by roughly 200–235 MiB. Startup readback improves modestly, from 7.335/7.310 s to 7.127/7.076 s. Keeping System as default is supported by a repeated measured tradeoff, not lack of courage to merge. A different CPU-bound workload could warrant a different result, but that is not established here.

Sun-horizon batching is also integrated. The main log records deterministic payload matches, positive/negative certificate checks, five-page cook at 5.49 s and 32.69 MB working set, later ten-page cook at 16.28 s, and 84 cook/world tests after integration. Its retained branch is not waiting for global performance acceptance.

Evidence: [allocator plan/results](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/docs/goals/tamriel/VIEWER_ALLOCATOR_PLAN.md#L150-L181); [horizon integration](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/docs/goals/tamriel/STATE.md#L8991-L9003).

## 8. Historical work branches

All “equivalent integration” rows below have verified stable patch-ID equality for every branch commit, rather than only the tip subject. These refs are not ancestors of main as original commits; their work is nevertheless already integrated.

| Historical branch | Head | Ahead / behind | Equivalent integration in main | Decision |
|---|---|---:|---|---|
| `work/coastal-highlands-assets` | `fbf12b906e07` | 2 / 207 | `3a36237e93b5`; all 2 branch commit comparison(s) match | Already integrated; no re-merge needed |
| `work/coastal-highlands-continental` | `39e947248cc7` | 5 / 207 | `5a40a0fe6415`; all 5 branch commit comparison(s) match | Already integrated; no re-merge needed |
| `work/exterior-stress-corpus` | `53844787bff7` | 1 / 364 | `88d7b9ef0994`; all 1 branch commit comparison(s) match | Already integrated; no re-merge needed |
| `work/grass-patch-index` | `c9c42524619d` | 1 / 384 | `5e9d395ffa4b`; all 1 branch commit comparison(s) match | Already integrated; no re-merge needed |
| `work/pack` | `42a975801de7` | 2 / 470 | `c45798edff13`; all 2 branch commit comparison(s) match | Already integrated; no re-merge needed |
| `work/portal-endpoints-records` | `bc3dab655f8e` | 1 / 336 | `feb73db93220`; all 1 branch commit comparison(s) match | Already integrated; no re-merge needed |
| `work/streamed-skin-native-proof-224adc8` | `224adc8d7517` | 1 / 214 | None for the parallel sampler | Rejected on repeated p95/p99 regression; retain serial implementation |
| `work/terrain-cook` | `3765e108140c` | 2 / 424 | `21588990ab4c`; all 2 branch commit comparison(s) match | Already integrated; no re-merge needed |
| `work/terrain-coverage` | `93f8095673c2` | 2 / 406 | `3a47e7906fef`; all 2 branch commit comparison(s) match | Already integrated; no re-merge needed |
| `work/terrain-coverage-review` | `fb3d4f54f1ba` | 1 / 406 | `5e657f9ba5b0`; all 1 branch commit comparison(s) match | Already integrated; no re-merge needed |
| `work/terrain-overview-cook` | `ed3e165e8925` | 3 / 400 | `65f71886f7cd`; all 3 branch commit comparison(s) match | Already integrated; no re-merge needed |
| `work/terrain-pages` | `1f4119106058` | 2 / 424 | `862e9ed1c3cb`; all 2 branch commit comparison(s) match | Already integrated; no re-merge needed |
| `work/terrain-proof` | `517d80bf34dc` | 1 / 424 | `f75b8f620a95`; all 1 branch commit comparison(s) match | Already integrated; no re-merge needed |
| `work/terrain-runtime` | `c149f3f05f2c` | 2 / 424 | `9343f61f7532`; all 2 branch commit comparison(s) match | Already integrated; no re-merge needed |
| `work/texture-data` | `c4571faae4c2` | 1 / 457 | `70b408bcac8c`; all 1 branch commit comparison(s) match | Already integrated; no re-merge needed |
| `work/view-index` | `441310c3d840` | 1 / 457 | `ca7c299d260b`; all 1 branch commit comparison(s) match | Already integrated; no re-merge needed |
| `work/viewer` | `1c354edf957d` | 2 / 470 | `c596e3873501`; all 2 branch commit comparison(s) match | Already integrated; no re-merge needed |
| `work/world` | `60be75ec65d4` | 4 / 470 | `0415b794a0fa`; all 4 branch commit comparison(s) match | Already integrated; no re-merge needed |


The remaining parallel-skin branch was explicitly rejected after A/B/B/A. App p95 worsened 9.348→13.190 and 9.696→13.049 ms; Game p95 worsened 4.103→7.009 and 4.154→6.699 ms, despite a lower Game median. Game p99 rose from about 4.58 ms to 8.19/8.39 ms. Main's sampler is still serial. This is a legitimate performance rejection, not an unmeasured branch waiting indefinitely. It is outside the current lighting/shadow/reflection scope and should not be reopened as a dependency.

Evidence: [skin rejection](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/docs/goals/tamriel/STATE.md#L5083-L5121), `equivalence-results.json`, `source-main/crates/mundus-viewer/src/skin.rs`.

## 9. A practical merge policy for this repository

Use two separate decisions:

- **Source integration:** reviewed mechanism, valid tests/build on the integrated tree, conservative fallback, diagnostics opt-in and known flags preserved. Passing code can enter main as optional support without declaring all renderer goals complete.
- **Default feature acceptance:** actual useful output in the target conditions plus the agreed subsystem budget and bounded regression checks. A successful GI dispatch without useful lit-inside coverage does not pass; a reflection matrix calculation without native image publication does not pass.

The current evidence supports moving reviewed C3 and targeted owner/renderer slices toward main. It supports continuing specific GI-publication, water-native and deferred-oak controls. It supports leaving the CPU pregraph switches off until their timing value is demonstrated, and retaining System as the measured allocator default. It does not support one broad requirement that all outstanding work solve full-scene 120 FPS before anything can merge.

Scope limitation: source differences and documentation were audited, and the supplied native artifact summaries were cross-checked for the recorded hypotheses. No complete multi-platform build or live GPU regression was run here. Existing pass counts are reported historical evidence, not tests newly executed by this audit.

