# Unified Resource Residency & Streaming

Starting revision is `5fce4266df32b66dcedcbe54ff6f712f900ca291` on `goal/engine-foundation`.
[Goal and acceptance](GOAL.md) records the original scope.

## Work plan

1. Preserve an executable and run cold and warm startup on the original Coastal world, in both ordinary modes.
2. Separate outstanding mesh reads, decodes, uploads and publication by exact asset and request generation. Keep exact staging and backing grants, priority, coverage fallback, bounded work and cancellation. Measure real overlap and queue delay.
3. Move terrain, vegetation, HLOD, shadow and reflection allocations into the shared memory policy. Price GPU backing once per actual descriptor or allocator extent and host payload separately. Keep active coverage and submitted references pinned. Retire incompatible content separately from pressure-based eviction of reusable resources.
4. Distinguish residency from selection and investigate the historical retention p95 effect with actual view, shadow and reflection submissions. Use the archived case to localize the expensive interval before new native runs. Remove obsolete local capacity settings after their actual owners have migrated.
5. Generate a separate, deterministic Coastal workload through ordinary authoring, asset conversion and cooking. Prove distinct cooked payload counts, authored LOD/mip variation, real formats and PBR channels, and traversal working-set changes.
6. Run sequential native game and editor verification on the original and expanded worlds. Record controlled memory cycles, revisits, turns, warm traversal, submitted work and CPU overhead. Compare results against the complete acceptance list.

## Current evidence

- Repeated startup against the same pinned release executable, original 484,108-placement Coastal corpus, pack and 3440×1440 configuration reached main `GPU ready` in 4.05 s cold and 3.53 s warm in the editor, and 8.08 s cold and 4.55 s warm in the packed game. Times are process start to observed marker. Cold and warm refer to a private application profile. The OS filesystem and driver shader caches were not flushed. The editor's warm placement resolve read zero canonical scene payload bytes and wrote no replacement pages. [Receipts](../../../artifacts/unified-residency/baseline-5fce4266/)
- Replaying historical `29116d4` archived draw bindings over the 97 foreground distance bins found 2.16% fewer triangles in bound static geometry in both retention comparisons. Most of that LOD shift occurred outside the first 1,024 m, where every p95-or-slower sample of each arm fell. The archives only time the whole GPU graph. Bound, potentially culled geometry does not establish executed main or shadow workload. This setup lacked a planar reflection camera. [Archived runs](../../../artifacts/coastal-highlands/lod-retention-analysis/)
- Source inspection found a single application mesh job across worker and upload phases and a single render-world pre-allocation gate. Independent allocator and application changes are underway in isolated worktrees.
- Shared logical and physical admission is presently active for textures and streamed meshes. Other owners have distinct allocation and retirement units. The immediate render target, opaque export and temporal history are three separate reflection allocations. Terrain sample images differ from their shared patch mesh. Packed static model buffers are shared by page, and small pieces of a GPU array are reusable slots rather than freed backing.
- The ledger now separates consumer identity from dedicated or allocator-managed backing. The first added owner is the ordinary planar camera target. In the intermediate release `e99ffea9` both modes charged the exact 2,880,000 B RGBA16F descriptor at 800×450, retired it at a 3 MiB shared cap, released its ID after the GPU queue callback, and admitted an equal fresh allocation after the cap lifted. The ordinary target stays reusable while its camera and camera-owned attachments are removed. A denied target suppresses speculative reflected detail demand until readmission. These last two changes need integrated verification. Replacement-device re-admission, opaque exports, compact planar allocations and SSR history remain open. [Game receipt](../../../artifacts/unified-residency/mirror-pressure-game-000518/receipt.json) · [Editor receipt](../../../artifacts/unified-residency/mirror-pressure-editor-000552/receipt.json)
- The asset-diversity generator is underway in a separate worktree. The current world and viewer path only admits sRGB RGBA8 base-color textures. Production material channel and GPU format support is required for the extended workload.

## Next integration

Connect the per-ID mesh lifecycle in both worlds. Bring the first additional resource owner onto the shared budget and prove that residency, validity and demand can vary independently. Keep the original Coastal baseline for matched checks and leave all open acceptance requirements visible.
