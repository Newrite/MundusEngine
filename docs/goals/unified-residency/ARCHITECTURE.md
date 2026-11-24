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

## Verification

Use [the current journal](STATE.md) for native receipts, software revisions and open acceptance items. Keep logical charge, sampled device memory, host commitment and cache reuse events separate. A reuse event is an observed handoff. Several returns may refer to the same underlying asset.
