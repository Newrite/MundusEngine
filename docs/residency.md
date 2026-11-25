# Resource residency and streaming

## Ownership and admission

The application memory pool admits GPU backing and host working memory separately. It observes native device and host headroom. On unified memory it also evaluates the combined physical cost. A consumer holds a lease from admission through preparation, confirmed residency and queue-fenced retirement. Reuse keeps the existing lease and physical identity. The synthetic streaming cap applies to reclaimable and ordinary streaming backing. Active stock shadow attachments count toward device usage as pinned reservations. A dormant attachment becomes reclaimable on the same lease.

| Owner | Admission unit | Reuse and reclamation |
| --- | --- | --- |
| Mesh geometry | Exact asset and LOD in managed mesh slabs, plus staging and applicable CPU sidecars | Keep valid dormant tiers. Match request generation before binding. Reclaim lower-priority dormant tiers before replacing coverage. |
| Textures | Exact asset, format and resident mip tail | Keep the exact rendered image while valid. Reuse the image on return. Release dormant tails subject to binding and queue lifetime. |
| Terrain | Sample image backing for near and overview tiles | Publish a balanced near cut before revealing placements. Keep valid withdrawn tiles while headroom permits. Terrain edits and GPU recovery invalidate affected generations. |
| Static model and HLOD | Exact shared instance page buffer and separately admitted forest projection data | Share page storage across views. Trim eligible pages outside the current and attempted cuts. Use stock instances when the exact batched backing cannot be admitted. |
| Vegetation | Shared field, chunk and mask/height buffers plus per-view buffers | Reuse source descriptors across views. Preserve current source edits. Dormant backing enters shared pressure reclamation. |
| Shadows | Stock depth arrays, restored C2/C3 arrays and live caster arena buffers and alpha mips | Retain compatible stock backing across view demand changes. Retire restored C2 before C3. Stock submission supplies coverage while optional backing is unavailable. |
| Reflections | Planar target, opaque exports, temporal history, compact donor and target backing | Share existing scene resources. Park optional view backing and reuse valid descriptors. Release withdrawn resources through the submitting queue. |

## Streaming and presentation

The current and attempted camera cuts determine packed placement demand. The cut includes supported secondary views and offscreen shadow casters. Offline export and certified mass restore can explicitly request the complete caster domain. Ordinary placement reads and preparation hold bounded grants. Stale results lose their publication authority even when their worker finishes later.

The ordinary editor uses the same page scheduler and renderer confirmation. The editable scene retains its original placement order and owns the source rows. Workers snapshot only the admitted authored page. An edit refits its page bounds and updates the existing grouped draw. Deferred picks validate the page owner and ordinal. Cooked products and packed shadow and ray certificates still use their authenticated packed sources.

Mesh reads and decodes can continue while prior uploads await render acknowledgment. Texture streaming has separate read and acknowledgment windows. When a cold main-view cut needs memory, the mesh scheduler protects a group of exact pending coarse tiers. The available preparation slots and shared GPU and host limits bound the group. Each actual read admits its own staging and backing charges. Lost demand, standby reuse and successful admission remove the corresponding claim. The shared policy retains inter-owner coverage arbitration and queue-fenced reclamation.

Publication checks the exact generation and renderer identity. Draw selection continues to apply the relevant view and asset policy when additional LODs or mips are resident. Published spatial detail and explicitly prefetched shadow tiers keep their current view roles while needed. Both use the same mesh account as other resident tiers. They can reuse an existing confirmed handle without a new reservation and withdraw valid displaced tiers into common dormant storage.

Private placement packs keep independently addressable canonical and effective keys. For identical cold payloads both entries reference one physical packed range. An override can replace the effective entry in a later transaction without rewriting the canonical payload.

## Specialized ownership

The shared broker covers the live shadow producer's caster buffers and alpha mip tails. The opt-in producer's small D32 atlas remains locally bounded. Withdrawal of the producer releases the atlas with its confirmed backing. Terrain retains specialized topology, and far grass keeps fixed draw support separate from its reclaimable source and view data. The authored editor retains its CPU scene for edits and uses its existing disk forest product builder. Its active draw pages share the residency broker with the other ordinary scene consumers.

## Verification and historical scale

Keep logical charge, allocator growth, sampled device usage and host commitment distinct. Compare cold and warm starts on the original world, then traverse the distinct cooked assets in the Expanded world. Include holds, turns and repeated visits, memory pressure and recovery, game and editor, queue latency, reads/reuse/uploads, bound detail, retirement and frame-critical CPU. Match the view and submitted work across arms. [Workloads](benchmarks.md) · [Measurement](performance.md)

Historical Windows RTX 4070 release measurements at `b5f4f326` used these workloads. Startup was timed from process launch to the viewer’s `GPU ready` marker. Cold and warm describe the private application caches. OS file-cache state and complete target-detail coverage were outside that measurement. The original startup comparison at `5fce4266` measured 8.375/4.531 s cold/warm in the game and 4.046/3.437 s in the editor.

| Workload at b5f4f326 | Observation |
| --- | --- |
| Original Coastal at 3440×1440 | Game startup 5.250/2.829 s cold/warm, editor 3.328/3.125 s. Game and editor requested 829 and 832 startup pages. |
| Expanded game, fixed 160 MiB interval, four 4,800 m laps | Peak managed charge 167,772,140 B. At seven late leg boundaries the device-local sample was 1,636,720,640 B. The last six legs had zero placement coverage holds. |
| Expanded ordinary editor, 96 MiB pressure cycle | Streaming charge 127,206,486 → 100,663,282 → 159,796,028 B. Outstanding retirement drained by recovery. |

Receipts are local under `artifacts/unified-residency/wave-native-033241/`. The unrestricted traversal continued warming after recovery. Large-scene pressure tests found other eligible resources before forcing an offscreen model-page detach. Coverage of that path and device invalidation includes CPU tests. The repeated standby experiment left an unattributed offset under 0.16 ms p95. These observations apply to the specified runs.

## Material witness

The receiver fixture targets one opaque placement in the packed V8 Coastal streaming corpus. It resolves the placement through its cooked page and observes its ordinary draw. The renderer verifies the queued main-view mesh and tangent layout, the material instance, and the three prepared texture view and sampler bindings.

Set `MUNDUS_C3_RECEIVER_FIXTURE` to the [receiver fixture](../tools/fixtures/coastal-v8-material-witness.json). Use the expanded pack and a Coastal viewer configuration with `profiling.startup_coverage` enabled. Run the terrain-flight route with `--flight-profile valley-still` and `--resolution 1280x720`. Clear the fixture environment variable before running other routes.

A complete run writes `startup-target.png` and `startup_coverage.json`. The `material_witness` entry identifies the placement, draw, material and mesh. Its three texture entries must have distinct GPU image IDs, sufficient resident mips, and both `cpu_matches` and `render_matches` set. The scoped generation must match the ready `target_capture` receipt for the screenshot.

The scoped proof waits for the nearby terrain and the named draw. Room-wide coverage and traversal have their own acceptance runs.
