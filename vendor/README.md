# Local dependency patches

[Workspace Cargo patches](../Cargo.toml) select the local Bevy crates, `offset-allocator` and `wgpu-core` for registry dependencies. The [viewer manifest](../crates/mundus-viewer/Cargo.toml) selects Grass, Water and Wilderness by path. Keep these crates on the same resolved Bevy API and shader contracts.

## Bevy 0.20.1

The five packages share [upstream revision `a0577b5c6a7b208719dd761c5c6a7a539e472a97`](https://github.com/bevyengine/bevy/tree/a0577b5c6a7b208719dd761c5c6a7a539e472a97). Each crate contains the package VCS metadata and upstream licenses.

The optional deferred frame diagnostic specializes the existing lighting
draw for one requesting camera. It records selected effective G-buffer and
PBR accumulator values through a temporary storage binding. The same draw
still produces ordinary lit color. The uninstrumented pipeline keeps the
stock bindings and outputs.

The optional geometry diagnostic replays prepared forward and deferred
commands through compatible pipelines. Coverage includes stock opaque and
masked meshes, streamed Wilderness terrain and the per-camera procedural
grass draw. The replay keeps the ordinary vertex paths, counted arguments
and regional forest lease ranges. Filled wire edges and triangle area
qualify against read-only primary depth. Overdraw counts admitted covered
samples before depth. Primary passes retain ownership of draw receipts and
the usual coverage updates.
[Geometry channels](../crates/mundus-viewer/src/render/diagnostics/README.md#geometry-channels).
A separate request-scoped Wilderness surface variant reuses its prepared forward
draw, real depth and the forward material-input helper for color and normal.
It adds one replay for all requested terrain values, with no terrain lighting replay.

An open-world diagnostic request observes the ordinary opaque, deferred,
directional and linked mirror passes. The collector records native draws and
selected geometry after their binding checks. It copies bounded counted
arguments only on request, then qualifies the receipt after submission.
The producer views reuse the bound atlas and opaque exports. Their
receipts carry the physical layer, caster projection and actual water
texture bindings.
The optional feature adds copy-source usage to the existing static scene
argument buffers. [Open-world channels](../crates/mundus-viewer/src/render/diagnostics/README.md#open-world-submissions-and-terrain).

The PBR `bevy_core_pipeline::gbuffer_work=debug` census compares the prepared
stock and selected color draw ranges against the counted indirect run key.
It reports observed selection events and known model rows without changing
asset admission or submission.

The mesh and deferred lighting specializers share the mapping from view key
bits to tone mapping, debanding, and shadow-filter shader definitions. Each
pass assembles its own descriptor and retains its attachment and feature gates.

The Editor main eye opts into a single-sample integer placement attachment
shared by the forward and deferred prepasses. PBR writes the current model
row's tag after material discard. The Editor and explicitly requested Game
diagnostics use the same cache, which extracts sparse tag changes from
existing static draw owners. Generated grass writes zero and the background
motion-vector draw preserves existing IDs. Other views use their ordinary
attachments and shaders. With the optional `render-debug` feature, the
resolved AO pass records its producing frame for a requested diagnostic view
without changing the attachment or the legacy AO readback.

The Editor selection depth replay resolves individual rows in prepared
direct bins, model-owned aliases, static color LOD jobs and sorted
transparent draws. PBR reuses each row's vertex path and depth alpha test in
a private depth-only variant. The view opt-in leaves the normal prepass
attachments and submission on their existing paths. Sorted replay consumes
selected row receipts from current-frame batching and preserves the ranges of
ordinary mesh and custom draw commands.

Wilderness shares biplanar weights, projection axes, and normal blending
between the clipmap composite and near overlay. Each shader owns its sampling
and derivatives.

| Crate | Local contract | Verification when changing the fork |
| --- | --- | --- |
| [Camera](bevy_camera) | Per-view candidates feed visibility for managed placements. An opted-in view keeps tagged resident batches in its roster across frustum changes while respecting layers, inherited visibility and coverage scopes. Standby candidates can return through stock culling. `PhysicalViewport` lets an owner such as the installed Editor supply current physical viewport bounds without automatic DPI rescaling by Render. | Exercise main, portal and planar views with changing placement, coverage and camera visibility. |
| [Light](bevy_light) | Spatial pages supply eligible point, spot and directional candidates. Fitted directional cascades can share work across compatible eyes. Held candidates still depend on current stock eligibility and scoped scene changes. | Compare fitted and fallback cascade coverage and local-light caster lists during motion, publication and invalidation. |
| [Core Pipeline](bevy_core_pipeline/UPSTREAM.md) | Forward and deferred prepasses expose timing at their attachment boundaries. AO replay records normal-on and normal-off variants on scratch attachments before the stock pass. | Check paired attachment, draw and submission receipts in a [contact trace](../tools/verify_contact_trace_probe.py). |
| [PBR](bevy_pbr) | Exact shader/layout keys reuse stock material and prepass pipelines. The main eye can request ordinary deferred pipeline specialization from a static mesh layout and its prepared material before any instance makes a draw request. One cache-owned worker shares asynchronous startup compilation between the nominated main-color and regional directional canopy pipelines and rotates requests across ordinary shader retries. Direct rigid instance groups retain their render sources across camera-only changes and refresh them on source component changes or removal. A masked directional caster can switch to a certified position-only alternative after its allocation and fragment-free depth pipeline are ready. Direct directional passes defer stock pipeline binding when compact variants can replace it. Prepared forest and compact shadow geometry and retained local or directional depth extend stock passes. Effects include contact shadows, full and half VBAO, atmosphere/probe reuse, opaque exports, SSR history and fog. A main-eye regional successor can prepare beside an active packet and transfer canonical coverage at extraction while preserving unchanged stock routing. A same-roster main-eye per-tree successor also preserves the stock watcher and verifies both deferred phases against a submitted grazing incumbent. | Check indexed and non-indexed instance draws, LOD replacement, shadows and reflection readbacks. Match optical and GPU checks to the pass affected. |
| [Render](bevy_render) | Managed mesh preparation and dedicated GPU backing pass through physical memory admission. Prepared draw ranges, capture receipts and render timestamps preserve exact asset, view and submission identity. Offscreen startup uses a one-shot GPU completion callback on the approved camera's final Image output pass. Bindless material slabs retain descriptors while their resource arrays and backing buffers remain valid. The trailing queue submit flushes writes and advances callbacks even on frames with no readback commands. | Confirm admission, reuse, rejection and fenced retirement under shared pressure. Validate screenshots, readbacks, ordinary and Tracy timestamp joins, and phase coverage. |

The [static GPU scene](../crates/mundus-viewer/src/render/README.md#static-gpu-scene)
shares one physical model binding across multiple logical placement pages. The
PBR fork consumes membership changes from the deferred queue and prepares
counted indexed multidraw commands using the main eye's resident model and
mesh slabs. The Render fork separates external model owners from stock
preprocessing rows while retaining their exact queued witnesses. The Core
Pipeline fork runs culling on the same encoder before the early deferred attachments are drawn.
Startup can withhold a camera's final upscaling output while its intermediate
passes prepare. A single-window startup can opt in to keeping one covered
render graph in flight. GPU completion opens the next covered graph while
resource preparation and upload flushing continue every update. The first
approved graph and independent presentation or readback work can run immediately.
A render-local approval identifies the exact camera, request and frame.
The Render fork acknowledges that frame only when its final output
draw reached the acquired primary swapchain view and that image was handed to
the presentation queue. An explicitly declared overlay preserves the recorded
draw if it loads that output, blits the same intermediate color view in the
same frame, and immediately follows the last witnessed camera on that target.
An intermediate-only camera can change the source for a later blit while the
previously written surface remains intact. The overlay names its base camera
and must keep the base scene in the composition. Other final writes replace
the recorded draw. Native display timing belongs to the platform.
Main-color representation changes resolve the selected mesh allocation,
decode metadata, pipeline and material through the existing owners. The
selected opaque or masked lane shares the source model rows with the
directional and direct paths.
Dormant static storage keeps its page and uploaded rows outside the active
prepare set. Reactivation validates the current bindings before exposing rows
to direct draws, aliases, or coverage witnesses.
The directional queue publishes rigid caster membership after coverage
arbitration. The PBR fork reuses persistent model bindings and selected
geometry for coalesced cascade arguments. DX12 encodes these CPU-known
arguments as direct draws with shared bindings so the shadow shader receives
the base instance. Vulkan uploads and consumes the counted run. Separate native early
cascade encoders preserve graph submission order.

Stock binned argument generation and draw submission share the counted
multidraw eligibility check. On DX12 the stock phases use fixed slots and
write zero instance counts for culled batches. The main G-buffer's separate
instance vertex stream still supports counted draws. The prepass materializes
the shader's instance builtin once for direct and stock draws so HLSL uses
the correct base instance. The selected color LOD keeps the material slot and
metadata index in a two-word immediate struct for the HLSL backend.
[Native identity fixtures](../crates/mundus-viewer/examples/README.md#native-indirect-draw-identity)

Ordinary direct mesh phases can deactivate a bin while retaining its prepared
key. Reactivation uses the current instance input from the existing mesh owner.
The surface and prepass specializations record phase participation so an exit
can go to the owning lane and deferred materials can skip the stock surface
queue. The change-list iterator walks sorted visibility additions directly and
resolves pending retries against the current render entity. [Bevy pending retry fix](https://github.com/bevyengine/bevy/pull/25816)

Stock per-(view, phase) preprocessing state is frame-local.
`clear_scene_unpacking_buffers` clears every retained view's unpacking jobs, not
only the views that produce work this frame, and `prepare_preprocess_bind_groups`
empties both bind-group maps before rebuilding them, including on its early
return. The shared metadata arrays are rebuilt every frame, so a job or group
that outlived its view's phase — a retained local-shadow root whose light left
eligibility, or a camera that dropped a prepass — would otherwise dispatch
another view's metadata slot. [Stale-view fixture](../crates/mundus-viewer/examples/README.md#local-shadow-view-reentry)

Storage-path morph descriptors are readiness-gated at the producer. Morph
extraction captures the mesh asset, a missing render mesh or its morph-target
allocation marks the instance pending. The GPU instance builder withdraws a
published row with a pending morph descriptor and invalidates its cached
draws because extraction has already repacked the weights. The existing
re-extraction retry publishes the instance once its descriptor exists.
An ordinary mesh without morph targets is never pending. The shader
bounds-checks the descriptor before reading `weight_count`. The previous-weight
read checks the offset against
the previous-weight storage before forming an index, falling back to the current
weight when history is missing or too short. [Morph fixture](../crates/mundus-viewer/examples/README.md#morph-descriptor-and-history)

An authoritative main-eye regional cut can hold a newly published donor out
of color submission while its ordinary bindings and independent passes warm.
The extraction guard checks the new physical backing and current footprint
before committing the routing delta. A change in logical coverage requires
whole stock draws that account for the exact rows released and absorbed.
Released stock warms its visible phases while the incumbent still covers it.
Unchanged ordinary residuals and shared aliases retain their draw identities.

Off-frustum directional warmup specializes from the current prepared mesh
and material and records a shader-only receipt for the exact caster and
cascade. Visible stock casters still require ordinary extraction and queue
readiness. A missing prepared mesh keeps visible specialization pending.

Light visibility defers exact covered C3 page members. The render extraction handoff pins the matching physical pipeline and backing or restores their stock visibility before extraction. The PBR directional pass draws independently streamed regional geometry and preserves ordinary casters outside the cut. [Regional depth contract](../crates/mundus-viewer/src/forest_tier_startup/README.md)

A regional draw receipt tracks physical submission separately from authority to suppress stock casters. Rejection revokes that authority for its projection and fences delayed completion by frame sequence and live allocation identity.

Sparse shadow fragment samples preserve active regional coverage and classify its position-only pipeline as fragment-free. The same regional draw can keep its stock deferral through the sampled frame.

Directional forest preparation waits for current view bindings and finishes
before mesh queueing. Placing its exclusive system inside the queue would
delay stock shadow admission behind other mesh queues even when forest
coverage is disabled.
Both canopy upload paths share the packed layout and projection eligibility
checks. The regional path can reclaim its host upload payload while keeping
its draw identity and GPU readiness receipt.

The direct main G-buffer borrows the current prepared phase and resolves view
and pipeline state outside the stock rigid per-item commands. It emits the
same indexed draws in phase order and records their physical receipts. Custom
draws, range aliases and unsupported inputs use their registered commands.
The direct view supplies CPU-managed instance ranges and authored LOD
overrides. Stock GPU indirect preprocessing uses a different instance stream
and cannot substitute for those owners by changing the camera flag alone.

The main color lease checks a regional product's canonical source coverage
when the packet is built. The placement owner can supply authoritative
coverage and the whole ordinary draws already present in the eye. The
renderer checks indexed geometry, model storage, materials and the deferred
pipeline, then revalidates them before extraction. This grants coverage
independently of visibility. The renderer queues only visible parts of the
ready cut and reports physical submissions separately. An exact successor
can reuse the guarded alias backing when a stock page publishes and changes
the physical roster. Invalidation restores materialized stock candidates
before extraction, and ordinary stock fallback remains eligible for the
static GPU scene while an authoritative packet is warming or inactive.
An unchanged material group, model row slot and deferred phase can adopt a
rebuilt bind group. An unchanged mesh upload generation and indexed layout can
adopt relocated allocator slices. The guard checks the existing authored
snapshot and the remaining draw bindings before reusing coverage.
Directional, local-light
and reflected color retain separate coverage. The static G-buffer dispatch list
references stable job slots and updates only when admitted membership changes.
The G-buffer diagnostic separates admitted and dispatched jobs, retained
job spans, allocated slot capacity, and active-list uploads.

## Exterior renderers and allocator

| Crate and source | Local contract | Verification when changing the fork |
| --- | --- | --- |
| [Bevy Grass](bevy_grass) 0.20.6, [`6e93deb8`](https://github.com/GEMI/bevy-grass/tree/6e93deb85e623bcbd2b0212ba11e22c893f4446b) | Authored placement fields drive shared GPU source data and per-view backing. RTGI source ownership depends on the exact field and submission revision. | Test cold and retained admission, editor revisions, portal and planar views, and grass clearance where RTGI is enabled. |
| [Bevy Water](bevy_water) 0.20.0, [`8968963c`](https://github.com/Neopallium/bevy_water/tree/8968963c40cd011fa6c85cffc2ce508b8545b017) | Authored finite surfaces compose current SSR and their room's planar reflection and consume the available fog prefix. Reflection backing follows viewer and render-world ownership. | Run the viewer's `water-reflection` readback and exercise room invalidation and fallback. |
| [Bevy Wilderness](bevy_wilderness/UPSTREAM.md) 0.1.0, [`324ef095`](https://github.com/stevesloan/bevy_wilderness/tree/324ef095dd759e49ad4f0c3431a6892584760d4d) | `StreamedTerrainPlugin` renders independently resident page cuts. Surface displacement agrees across forward, prepass and shadow draws. Terrain evaluates screen-space AO once after resolving albedo and rejects its own receiver plane in contact rays. The streamed far-grass uniform uses one persistent buffer binding with render-queue updates. Diagnostic routes can retain and inspect a streamed material's actual bound sample image. | Run `wilderness_shader`, the terrain editor and traversal readbacks, and the contact slope and blocker controls. |
| [Offset Allocator](offset-allocator/README.md) 0.2.0, [`9449d4d8`](https://github.com/pcwalton/offset-allocator/tree/9449d4d81be91396938b05894fad443f63093077) | `allocate_within` reuses free nodes wholly inside committed backing. Bounded search may inspect eligible bins when the ordinary allocation points outside that range. | Run the allocator's in-crate tests and the managed mesh reuse and pressure tests. |

## wgpu-core 30.0.2

The fork starts from the [registry release](https://crates.io/crates/wgpu-core/30.0.2) and carries the upstream [MIT](wgpu-core/LICENSE.MIT) and [Apache 2.0](wgpu-core/LICENSE.APACHE) licenses. Render-pass replay merges each live bind group's immutable resource usages once per pass and registers its initialization on first use. A pass reuses destroyed-resource checks for ordinary dependencies under the same device read guard. The command buffer retains each ordinary render-pass bind group once per pass, including groups replaced before any draw, for submission validation and retirement. Groups with external texture objects still track and check every occurrence. Dynamic offsets, HAL bindings and acceleration-structure use checks retain their order. Compute dispatches retain their per-dispatch tracking.

Texture initialization registration remembers when all subresources of a texture without render-attachment usage are initialized. This fact is monotonic and reused across passes and command buffers. Attachment discards are indexed by the owning live texture and retain their subresource order. Each render pass registers all attachment discards before replaying draws and bundles. Bind groups collapse identical texture usages and initialization ranges for tracking, including repeated fallback entries in texture arrays. The backend descriptor retains every slot.

## wgpu-hal 30.0.2

The fork starts from the [registry release](https://crates.io/crates/wgpu-hal/30.0.2) (archive SHA-256 `a57452fe453658e141aafdb09de1028afa498805fab518238ddf372a518813ff`) and carries the upstream [MIT](wgpu-hal/LICENSE.MIT) and [Apache 2.0](wgpu-hal/LICENSE.APACHE) licenses. The source change is confined to `src/vulkan/swapchain/native.rs`. The workspace root lockfile pins the dependency graph, so the fork omits the archive's standalone `Cargo.lock`.

On Windows the Vulkan swapchain waits on a fence after `vkAcquireNextImageKHR` to pace presentation through a DXGI-backed swapchain. The stock code maps a post-acquire `VK_TIMEOUT` to `DeviceError::Unexpected`, which wgpu-core treats as device loss.

The fork retains the image and its acquire slot across any post-acquire wait error. A timeout skips the frame and the next call waits for the same image. OOM and native device loss retain their error classifications. If fence reset fails, the image stays owned and the HAL records that the wait already completed. This prevents a second wait on a potentially reset fence during teardown.

Reconfigure and surface drop wait for the queue work and any unfinished acquire fence before destroying the synchronization objects. Vulkan treats a native `VK_ERROR_DEVICE_LOST` as completion for resource lifetime. Logical wgpu-core invalidation has no such effect. A cleanup operation that fails without establishing completion gets one retry. If completion remains unproven, teardown logs the failure and aborts before destroying the live handles. The HAL unconfigure API has no error return. [Upstream PR #11000](https://github.com/gfx-rs/wgpu/pull/11000) · [Vulkan WSI acquire waits](https://github.com/KhronosGroup/Vulkan-Docs/issues/1059) · [Vulkan device loss](https://docs.vulkan.org/spec/latest/chapters/devsandqueues.html#devsandqueues-lost-device)

- `MUNDUS_VK_ACQUIRE_TRACE=1` logs the previous-submission wait, `vkAcquireNextImageKHR` and post-acquire fence durations separately in nanoseconds. Each timeout stage has a distinct label. A non-timeout error from the previous-submission wait can return before the acquire trace row is emitted. [Trace reducer](../tools/summarize_vulkan_acquire.py)
- `MUNDUS_VK_ACQUIRE_TIMEOUT_MS` overrides the caller's timeout for local diagnosis. Ordinary viewer runs use the wgpu-core deadline.

## Provenance and updates

Registry archive SHA-256 values below are from the existing import records and pre-patch lockfiles. Wilderness comes from the source revision above with its MIT license.

| Package | Archive SHA-256 |
| --- | --- |
| `bevy_camera` | `bf4437e702d23468c52a80b5dab68409b41aad7e4973c09e15b2388530704704` |
| `bevy_core_pipeline` | [Core Pipeline import record](bevy_core_pipeline/UPSTREAM.md) |
| `bevy_grass` | `54ff7d7dec21b801fc3a147e4005448b6c011d7142045d9e57af8e4ed1929b07` |
| `bevy_light` | `a8454efb3391cff0b059470779e6bd4f2147c549833fa36e489f9b51019d7a0a` |
| `bevy_pbr` | `1138d6ed9bbcc43a4d83878062869c20d4292f1112b177acfc1a20cf6ae14f3e` |
| `bevy_render` | `0c74591faf8ff1b84beb59e93f05b233a03c62d1cbc446874bd2231b72dde184` |
| `bevy_water` | `ca0ac215ef93ff22443af4e0102853ebc3214f9c0a1c14689b3ee628127b8f2` |
| `offset-allocator` | `e234d535da3521eb95106f40f0b73483d80bfb3aacf27c40d7e2b72f1a3e00a2` |
| `wgpu-core` | `ad661da2ee99f208c30090b585284b2ab5b8bf2358ddf2d2215592808ec62f1a` |
| `wgpu-hal` | `a57452fe453658e141aafdb09de1028afa498805fab518238ddf372a518813ff` |

For an upgrade, compare the local directory with the verified upstream source to identify patches to carry forward. Preserve provenance and licenses and verify each affected contract. [Diagnostic tools](../tools/README.md)
