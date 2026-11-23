# GI, reflections, and volumetrics — pinned source audit

## Scope and authority

Repository: **Newrite/MundusEngine**. Audited main revision: **ce24733baeac026934d1059a3d538e6c616e4ed1**. This is a read-only audit. No repository code, configuration, branches, or runtime state was changed. Sources were fetched through the repository connector, saved beneath this directory, and checked against the Git blob IDs in the pinned recursive tree. SOURCE_MANIFEST.json records the snapshot and validation.

This report describes the executable source at the pinned revision. The repository's STATE.md also describes newer work on experimental branches; that prose is evidence of recorded experiments, not proof those changes are in main. The separate branch audit owns that distinction.

**Current user constraint:** performance acceptance belongs to the CPU, GPU, RAM, and VRAM budgets of lighting, shadows, GI, reflections, and volumetrics. It is **not a promise of 120 FPS for the entire scene**. The older wording in BOUNDED_GI_AND_REFLECTIONS.md:3–5 tying acceptance to an 8.33 ms full frame is superseded for the new goal. The preferred first reflection family is planar + SSR + dynamic cubemaps, with hardware RT optional later. Forking dependencies or adding crates is allowed; findings below do not lock the architecture.

No native GPU execution or compilation was performed for this audit. Runtime numbers quoted from STATE.md remain repository-reported historical evidence, not fresh measurements.

## Executive findings

1. **Main RTGI uses actual GPU hardware ray queries.** It creates wgpu BLAS/TLAS and a compute pipeline; trace.wgsl enables wgpu_ray_query and invokes rayQueryInitialize / rayQueryProceed. CPU work captures, reads, expands, uploads, and schedules scene data. It is inaccurate to label the current implementation “CPU rays.” [G1–G3]

2. **It is a bounded single-sun-bounce field, with substantial unsupported coverage.** It is not a general path tracer or a complete production DDGI system. It has no local-light or emissive-bounce integration, no sky sampling in the primary ray miss branch, and no distance-moment visibility interpolation. [G2–G6]

3. **The current contracts favor validity over coverage.** Changed page/terrain/material/space ownership withdraws a generation. Grass can be certified absent; present grass is not traced accurately. Unsupported masks become unknown, not alpha-tested ray intersections. These defenses are useful, but a field can spend its useful lifetime waiting, be withdrawn before publication, or publish covered black samples that do not illuminate the actual receiver. [G4, G7–G10]

4. **Current settings do not form a complete subsystem budget.** The 300 µs GPU setting estimates the next probe compute dispatch, using the previous dispatch's measured throughput. It does not cap scene upload, BLAS/TLAS work, query/readback overhead, raster lookup, or end-to-end age. The 600 µs build setting is a CPU slice checked after indivisible operations. The 16 MiB geometry value is reused by multiple independent accounts; it is not a measured total VRAM ceiling. [G1, G3, G11–G13]

5. **Main water has environment/PBR lighting, wave normals, and depth-dependent color/opacity. Main does not activate the researched scene-reflection paths.** There is no main viewer SSR component, planar camera, opaque-radiance reflection sampler, or six-face scene-capture scheduler in the audited files. The reflected-camera code belongs to a separate experimental fixture. [R1–R6]

6. **Vendored capabilities must be distinguished from activated features.** Bevy supplies SSR, localized environment-map probes/parallax correction, and realtime cubemap filtering. That does not supply Mundus' scene capture, streaming demand, update budgets, or coherent publication automatically. [R3–R6]

7. **There is no verified shared production sun-visibility representation for terrain, meshes, GI, and fog.** Raster terrain reads CSM; RTGI casts its own sun ray and can read a separate packed far-sun certificate; Wilderness has a separate shadow-ceiling field that streamed terrain does not currently use; fog samples shadow maps. [V1–V5]

8. **Atmosphere is active conditionally; local volumetric fog is not activated in the inspected main viewer.** The atmosphere includes aerial perspective and sky IBL. Its sunlight calculation does not test local trees or mountains. The vendored volumetric fog shader can raymarch directional, point, and spot lighting with shadow-map visibility, but the viewer does not create its required components. [V3–V7]

9. **GPU Graph CSV is not an all-lighting cost meter.** Environment-map filtering runs before the RenderGraph timer. RTGI's own system lacks an explicit after-begin ordering dependency relative to the aggregate timer. Separate subsystem spans must be joined by render submission and interpreted according to their real scope. [T1–T4]

## 1. Version and activation facts

The viewer manifest pins Bevy **=0.20.1**, wgpu **=30.0.2**, and local bevy_water **=0.20.0**, with water default features disabled and no SSR feature requested. bevy_pbr and bevy_render are patched from vendor by the root Cargo.toml. The rtgi-reference feature separately enables Bevy Solari and DLAA; that is not the normal custom RTGI code path. [G0]

Custom RTGI activates only when the optional ray_irradiance configuration is present. main.rs:501–505 rejects editor/authoring overrides for that path, and main.rs:683–685 installs it. rtgi::render_plugin selects Vulkan and functionality-priority feature negotiation. Startup explicitly exits with an error if the selected device lacks ray queries, acceleration-structure limits, required timestamp support, or the writable/filterable RGBA16F volume. This path does not silently select a software tracing backend on unsupported hardware. [G1]

For a future selectable profile, support/capability behavior should be a product contract. Keeping a reliable baseline while RT is unavailable or disabled is a goal requirement, not a property to assume from the present opt-in implementation.

## 2. What the GI computation actually does

### GPU work and field representation

gpu::build_mesh expands one float3 for each triangle corner, creates an OPAQUE BLAS with PREFER_FAST_TRACE, and uses Build mode. gpu::update creates a TLAS over placement transforms with one custom material index per instance. A local cache retains reusable BLAS whose Product keys are in the current job; it is private to this RTGI system. There is no evidence this is a common ray scene shared by renderer shadows or reflection passes. [G3]

trace::sample_bounce casts a primary ray from a probe inside the certified domain. A hit must have a supported donor material and facing geometry. The shader evaluates sunlight at that donor with a second hardware ray query. A confirmed lit hit contributes:

albedo × linear sun color × sun illuminance × max(N · L, 0) / π.

There is no point/spot-light loop, emissive material term, secondary diffuse bounce recursion, sky-texture ray-miss lookup, or specular transport in this integrator. A miss is returned as zero RGB and zero coverage, meaning unknown for this estimator. [G2]

The atlas is RGBA16F with dimensions (grid.x, 2 × grid.y, 3 × grid.z): six directional ambient-cube lobes, each storing premultiplied RGB and known coverage. Each probe uses deterministic spherical Fibonacci directions. The default 6 × 3 × 6 grid has 108 probes; at 32 directions per probe that is 3,456 primary rays, plus the applicable sunlight rays. Its raw atlas payload is 108 × 6 × 8 = **5,184 bytes**, before allocation overhead. This is a calculation from the exact layout, not measured VRAM. [G1–G2]

The consumer samples three lobes with linear texture filtering and combines them by squared normal components. No distance mean/variance, visibility-based spatial weights, probe relocation, classification, or temporal irradiance filter appears in this producer/consumer path. The goal document proposes some of those additions; they should not be called already implemented. [G5]

### Geometry and material coverage

| Class | Current admitted/query behavior | Consequence |
| --- | --- | --- |
| Opaque untextured rigid | Constant albedo and geometric normal, valid donor; ordinary opaque intersections can occlude sunlight. | Useful baseline, but not full material fidelity. |
| Generic textured opaque rigid | Material kind 1; can block a solar ray, but rigid_albedo returns unknown for bounce. | A populated ray scene does not imply textured surfaces donate GI. |
| One opted-in opaque textured material | Material kind 4; actual prepared raster mip-tail texture/view/sampler is borrowed; UV0 and interpolated vertex normals are stored. | Existing useful sharing avoids a duplicate texture, but is a deliberately narrow path. |
| Alpha-mask/blend | Nonpaged rooms reject these scenes. Paged assembly tags them kind 2 in OPAQUE triangle BLAS; primary/solar hits become unknown. Independent-rigid page admission may reject them earlier. | No tested alpha holes, cutoff, mip coverage, or two-sided foliage ray fidelity. |
| Skinned or morphing actors | Nonpaged skinned scene fails; paged skinned placement becomes an unknown bounds region. Direct rigid admission rejects skin/morph. | No dynamic actor ray pose/refit service. |
| Terrain | Geometry and albedo are reconstructed from the current confirmed raster terrain page/tile, including stitched overview identity. | Stronger ownership alignment than an unrelated low-detail terrain proxy. |
| Water | Bounds become unknown regions; water is not traced as an accurate transport surface. | Rays crossing that region lose certified contribution. |
| Grass | Conservative world-height bounds; optional current-raster grass witness can prove a domain disjoint from actual grass. | Absence proof reduces false unknowns; it does not make grass a valid ray caster/donor. |
| Portal aperture | Conservative thin slab tagged unknown. | Prevents importing unrepresented adjacent-space light, but does not transport light through portals. |

Evidence: scene::assemble, rigid_constant.wgsl, rigid_texture.wgsl, albedo::Selection, ray_draws::Guard, and terrain::ray. [G4, G6, G12–G14]

The selected textured material requires an opaque rigid cooked mesh, UV0, identity UV transform, no unlit flag, no metallic term/metallic-roughness texture, no normal map, back-face culling, no double-sidedness, no parallax depth map, and no diffuse/specular transmission. It samples level zero of the currently resident raster mip-tail view; this is intentionally the first resident mip, not necessarily the original full-resolution mip. Texture alpha is ignored because the admitted material must be opaque. [G6]

Rigid ray geometry is decoded from the cooked **LOD0** range in scene::Builder::add. Raster draw tickets prove current asset/preparation ownership, but the ray product is not simply the current raster vertex/index buffer. This is a design choice with memory, loading, and fidelity implications. The future goal should explicitly define permissible GI, shadow, and reflection geometry representations and their error bounds, rather than assume all three require the same LOD. [G4, G14]

### Direct light, environment fallback, and sky leakage

Direct raster light remains separate. The RTGI sun query does not replace the viewer's directional-light shadow maps. In Bevy PBR, a lightmap has first priority, then the irradiance field, then environment diffuse for the uncovered share. The field's coverage multiplies the environment replacement, while environment specular remains separate. Flat ambient has a separate contribution controlled by its own lightmap rule. The streamed terrain fork implements the same coverage-aware irradiance/environment split. [G5, G15]

This is a sensible “known versus unavailable” mechanism, but it is **not a proof of local sky visibility**. In unknown directions, the shader intentionally preserves the environment contribution. The environment-map module itself describes view maps as lighting enclosed interiors too. Consequently, roof/wall/canopy leakage needs an explicit acceptance test for the fallback as well as for the traced contribution. A conservative unknown result may avoid a false ray-light claim while still yielding an inappropriate visible environment term. This is a source-derived risk; the audit did not run an image test. [G2, G5, G15, R4]

A second separate leakage risk is spatial interpolation across a thin occluder. The existing atlas samples have no stored hit-distance visibility test between receiver and probe. High ray correctness at the probe is therefore insufficient to guarantee correct lighting at an interpolated receiver. Closed-room, thin-wall, narrow-gap, canopy-hole, and terrain-edge controls should judge linear HDR light at the receiver, not just aggregate ray counts.

### Publication, lifetime, and useful work

The exterior selector snaps the focus into a field region and clips the horizontal domain against one base terrain page, while allowing a confirmed overview tile to supply that page. Focus is either the pilot or an optional periodically read-back depth receiver. A region, crossing, room revision, source, draw ticket, or terrain identity change starts a different generation. Main keeps one asynchronous load; late results are discarded by generation. [G7–G8]

BLAS can be reused across jobs by product key, but main does not keep multiple independently reusable spatial irradiance regions. A field is built as one generation and published after its receipt completes. It does not implement an ongoing rolling probe refresh with a global dirty-region scheduler. Invalid owner/material/draw changes withdraw it. The optional grass gate can also retire the physical atlas before camera rendering by writing negative alpha, which the consumer excludes before computing overlap weight. [G7–G10]

Publication succeeds when covered_lobes is positive. That includes a fully known but black result. RasterReceipt proves that the exact atlas is bound and relevant shader pipelines are ready; it does not prove that a selected visible point lies inside the field or receives a nonzero lobe along its shading normal. The useful acceptance chain is:

**job completed → data current → atlas published → correct view bound → receiver inside → supported directional weight → measured linear contribution**.

The source already has much of the first half. The goal must require evidence for the last half. [G3, G7, G9]

## 3. CPU, GPU, memory, and freshness accounting

### Existing knobs and their precise scope

| Knob/default | Actual implementation | What it does not establish |
| --- | --- | --- |
| build_budget_us = 600 | Elapsed CPU slice for exterior work; same configured value also reaches ray-draw admission. In render, BLAS-loop elapsed time is checked after each product. | Not one shared 600 µs total across all phases, worker CPU, TLAS creation, and uploads. Not a GPU build ceiling. |
| gpu_budget_us = 300 | Next probe-dispatch size = budget / last measured per-probe cost; first batch calibrates with one probe. | Not full GI GPU time; no hard guarantee when one probe or changed throughput exceeds the estimate. |
| geometry_bytes = 16 MiB | Assembly accounting for atlas/tables/expanded geometry; separate limits also initialize environment bounds, positioned terrain, and ray-draw proofs. | Not a single global RAM+VRAM account; no measured AS allocation/scratch budget. |
| scene_read_bytes = 1 MiB | Caps room record or selected placement records; far-sun certificate shares remaining read allowance. | Not an all-VFS-byte ceiling: rigid mesh reads are separately constrained by geometry working-set checks. |
| field_meters = 64 | Snapped field size, clipped against world/base-page domain. | No promised world coverage, receiver coverage, or update latency. |
| grass_clearance_budget_us = none | Optional per-phase current-owner and disjointness work. | No actual grass traversal; total frame cost must account for every phase using the allowance. |
| receiver period/max_age | Optional viewport depth sampling cadence and maximum submitted-sample age. | No maximum GI field age or guaranteed completion before receiver moves. |

Evidence: Settings/default/validate, exterior::update, scene::load/paged/assemble, Trace::step, TerrainRaySources and EnvironmentBudget. [G1, G4, G7–G8, G11–G13]

### Timing caveats

The GPU batch timer encloses only the compute pass. The uniform queue write precedes its first timestamp; resolving/copying timestamps follows its end. trace_us is the sum of batch execution intervals for one completed field, not wall-clock generation latency and not per-frame total GI cost. BLAS and TLAS have separate timestamps. The code sums BLAS times, with a query-count cap, and reports how many builds were timed. [G3, G11]

Each next batch waits for the previous GPU mapping result. A small total trace duration can coexist with a generation that takes several render updates to finish and loses its owner before it becomes useful. Report both execution time and request-to-publish / publish-to-visible age, unfinished and revoked work, and useful receiver coverage.

GPU-frame timing writes a begin encoder before the RenderGraph Begin set and an end encoder after RenderGraph Render. However, environment-map downsampling/filtering runs in the outer Render schedule before RenderSystems::Render. Its command buffers can already be pending before graph begin. The recorded graph interval therefore excludes that work. The main RTGI system is constrained before camera_driver but has no explicit after-Begin dependency relative to this timer, so source ordering alone does not establish inclusion of all RTGI commands. The renderer preserves pending-buffer push order. [T1–T4]

For the new subsystem goal, require submission-linked spans for geometry upload, AS build/refit, ray traversal, integration, filtering, resource resolve/copy, final consumer sampling, cubemap capture/filter, planar secondary view, SSR, atmosphere, and fog. Use union of overlapping intervals within a consistent queue/submission; do not simply add overlapping or different-run medians. CPU phase time, CPU worker demand, GPU execution, queued latency, and physical display are different measures.

### Memory caveats

The 16 MiB parameter limits several independently tracked working sets; it does not prevent their coexistence. Terrain keeps extra CPU sample rows while raster geometry is resident, tracks those raw rows separately, and applies its own cap to captured positioned geometry. Assembly then expands triangle corners and uploads separate GPU tables. BLAS/TLAS allocations and their construction scratch are not charged by an explicit allocator or returned-size receipt in this code. [G3, G12–G13]

A future budget contract should count current, staging, pending-publication, and GPU-retired generations at their simultaneous peak. The same applies to reflections: source cubemap, six capture faces/depth, diffuse/specular filtered maps, filtering scratch, publication double buffering, per-view history, planar export copies, and portal-view resources. Raw texel-size arithmetic is useful planning evidence, but is not measured dedicated VRAM.

## 4. Reflections: what exists and what remains experimental

### Main water

The viewer adds WaterMaterialPlugin, constructs an authored water mesh, and creates an ExtendedMaterial with AlphaMode::Blend, roughness 0.24, reflectance 0.45, double-sided rendering, and water quality 2. Its wave normal is derived from the authored surface; depth prepass supplies depth-dependent water coloration/opacity. The shader then calls apply_pbr_lighting and ordinary post-lighting processing. It binds no scene-reflection source. [R1–R2]

The water extension's ssr feature switches it to deferred shader hooks and enables prepass, but the pinned viewer does not enable that feature. Bevy's regular ScreenSpaceReflections requires deferred receiving surfaces plus depth/deferred prepass; adding the camera component alone would not make the current transparent forward-water path a correct SSR material. [G0, R2–R3]

The main camera optionally gets AtmosphereEnvironmentMapLight. This provides sky IBL; it should not be described as a dynamic cubemap capture of nearby trees, buildings, or actors. [R1]

### Available Bevy components

The vendored PBR implementation supports view environment maps and local probes, roughness-dependent specular mips, overlap weighting, and parallax-corrected sampling. It also has GeneratedEnvironmentMapLight filtering from an existing cube source: copy, downsample, diffuse convolution, and GGX specular mip filtering. That is useful reusable machinery. It does not itself establish a Mundus six-camera capture scheduler, offscreen streaming coverage, per-face change prioritization, or coherent scene-capture publication. [R4–R6]

The separate branch audit confirms fbede27 is a fixture that compares IBL, SSR+IBL, and planar+IBL. Main STATE.md:9931–9942 records CPU checks and eight shader specializations passing, while all 18 native image pairs and GPU timing remained pending; it explicitly says Coastal does not include planar. This report does not upgrade those checks into a production or native visual/performance result. [D1]

### Suggested first profile, without architecture lock

Use planar, SSR, and dynamic/local cubemaps as the first comparison family because this matches the user's preference and existing source opportunities. Pick actual combination and resolution from measured receiver quality and subsystem cost.

- **Planar water/mirror:** full reflected camera transform and clip plane; consistent HDR source; no recursive water/portal capture; visibility/area/distance scheduling; separate demand for objects and occluders outside the main view. Count the complete second view, including its own preparation and shadow needs.
- **SSR:** confidence based on valid depth hit, screen borders, thickness, roughness, disocclusion, and temporal history. Use the same-view opaque radiance/depth/matrices. Preserve a fallback when the reflected object leaves the main screen.
- **Dynamic cubemaps:** bounded capture positions/influence volumes, coherent generations, budgeted face updates, mip filtering and parallax policy. Count every captured face and filtering pass. A saved VFS probe can seed the initial generation.
- **Composition:** select or blend incident specular radiance by validity, then apply the intended BRDF contribution once. Do not independently add full IBL, SSR, planar, and RT contributions.
- **Optional RT later:** only after useful shared ray-scene coverage and material fidelity are proven; reflection geometry needs may be stricter than diffuse-GI occlusion proxies.

These are work-package acceptance requirements; they do not require a specific render-graph design, vendor API, or crate.

## 5. Volumetrics and visibility consistency

Conditional Atmosphere setup creates Earth scattering and an AtmosphereEnvironmentMapLight on the main view. Aerial perspective integrates atmospheric density/scattering into a LUT. sample_local_inscattering uses atmospheric transmittance and a planetary ground intersection for sunlight; no local scene shadow-map, RTGI field, or Wilderness terrain ceiling is consulted there. Therefore sky/air haze is not evidence of mountain- or canopy-shadowed volumetric shafts. [V6–V7]

The vendored volumetric-fog renderer requires VolumetricFog on a view, FogVolume entities, and VolumetricLight sources. Those component activations were not found in the inspected main viewer source. Its shader raymarches volume segments, optional 3D density, extinction/scattering, and directional shadow-map visibility. It also has explicit clustered point and spot loops, despite its module documentation still saying “only directional.” Cite the actual shader when defining the available capability. [V3–V4]

Wilderness height fog is a separate analytic per-material effect with mist/haze layers and sun-direction glow. It does not march local sun occluders. Its shadow-ceiling field is another separate representation, storing ceiling, occluder distance, and ground height for terrain shadow lookup. Unbaked/out-of-bounds field samples return full sun. The current streamed terrain fragment calls terrain_apply_lighting with sun_vis = 1.0, while that lighting function still fetches raster directional shadows. [V1–V2, V5]

The RTGI far-sun certificate is yet another system. It is packed, matched to immutable input digest, source space, outgoing cell/domain, terrain layout, and authored sun; edited terrain is rejected. It can certify sunlight only when the local ray exits above the relevant conservative side threshold. It neither generates direct surface shadows nor feeds fog. [G2, G16]

A future visibility contract should specify what shadows ground, opaque meshes, alpha foliage, actors, water, and volume samples at every range. Reuse scene identity, page validity, and dirty-region information where useful, but compare representations by their actual fidelity and update cost. Do not promise “free shadows from GI probes”: diffuse irradiance is not a directional visibility field, and the current code does not implement that sharing.

## 6. Evidence-driven work packages for the goal

| Package | Concrete result to review | Acceptance evidence |
| --- | --- | --- |
| GI-1: budget and useful-coverage baseline | Exact pinned configurations, subsystem span map, allocation ledger, receiver coverage report. | Same input/route/view/light/AA and binary; p50/p95/p99 per CPU/GPU phase, peak RAM/VRAM, pending/retired bytes, maximum age, useful receiver percentage. Validate timestamp scope first. |
| GI-2: material and donor contract | Explicit support matrix for opaque textures, masks, foliage, skin, terrain, water, emitters, and local lights. | Positive/negative ray controls, actual raster mask/UV/mip/cutoff comparison, lit donor plus occluded control, supported normal/material response. Unknown recorded separately. |
| GI-3: usable moving field | Spatial reuse/retention and update scheduling chosen from measured alternatives. | Receiver remains inside a current field, useful directional coverage, nonzero linear HDR effect, bounded lag after motion/stop/turn/streaming/edit, immediate old-space rejection on cut. |
| GI-4: interpolation/fallback quality | Measured wall/roof/canopy leakage and stable outside-field behavior; distance moments or alternatives only if justified. | Thin wall, narrow gap, indirect-only room, outdoor shaded receiver, sky-visibility controls; separate traced RGB from replaced IBL and flat ambient. |
| REF-1: first reflection comparison | One reproducible scene and production-view integration for planar / SSR / cube choices. | Offscreen asymmetric marker, foreground occluder, actor motion, roughness ramp, water normals, near/far screen-edge motion, correct orientation/clipping and fallback. Full capture/resolve/filter/consumer cost. |
| REF-2: dynamic capture/residency | Budgeted six-face scene capture and coherent filtered publication. | Capture/filter queue age, face priority under change, no mixed-generation seams, offscreen streaming completeness, old-resource release, cut ownership, peak bytes. |
| VOL-1: shadowed atmosphere/fog study | Compare existing atmosphere, analytic fog, and activated shadowed fog for the required scene ranges. | Ridge/valley shadow in both ground and volume, canopy gaps, local-light volume occlusion, view/portal consistency, matching direct-visibility data, volume steps and covered pixels vs cost. |
| SHARED-1: reusable data/service decision | A measured decision about sharing geometry, visibility, cached radiance, residency, and invalidation. | Show costs avoided and costs added, differing GI/shadow/mirror fidelity needs, update/streaming failure modes. Dependency changes/forks allowed. No requirement that all consumers use one representation. |

Every package should keep tunable quality and budget parameters in authored configuration accessible through the project's VFS/data conventions. Thresholds should be chosen from measured controls and visible error, recorded with hardware/driver/resolution, and editable later. Record small-scene correctness, full-route useful coverage, and subsystem cost as separate gates. A fast empty/unknown field or unactivated effect cannot pass.

## 7. Source register

Links below use the pinned main SHA. Local line numbers correspond to the saved source snapshots.

- **G0 — Dependency/feature pin:** [crates/mundus-viewer/Cargo.toml:6–18](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/crates/mundus-viewer/Cargo.toml#L6-L18); root Cargo.toml patch section.
- **G1 — Configuration, support, activation, atlas:** [rtgi/mod.rs:37–153](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/crates/mundus-viewer/src/rtgi/mod.rs#L37-L153), install/atlas at 205–281; [main.rs:501–505](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/crates/mundus-viewer/src/main.rs#L501-L505), 683–685.
- **G2 — Exact integrator:** [rtgi/trace.wgsl:1–192](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/crates/mundus-viewer/src/rtgi/trace.wgsl#L1-L192).
- **G3 — AS, compute, timing, completion:** [rtgi/gpu.rs:52–107](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/crates/mundus-viewer/src/rtgi/gpu.rs#L52-L107), begin cache 156–189, update 196–459, receipt/timers 461–549.
- **G4 — Geometry/material assembly:** [rtgi/scene.rs:78–124](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/crates/mundus-viewer/src/rtgi/scene.rs#L78-L124), room reject 280–329, paged 342–411, assemble 422–588.
- **G5 — Consumer interpolation and coverage:** [vendor/bevy_pbr/src/light_probe/irradiance_volume.wesl:21–108](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/vendor/bevy_pbr/src/light_probe/irradiance_volume.wesl#L21-L108).
- **G6 — Narrow textured donor:** [rtgi/albedo.rs:202–268](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/crates/mundus-viewer/src/rtgi/albedo.rs#L202-L268); [rigid_texture.wgsl:1–44](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/crates/mundus-viewer/src/rtgi/rigid_texture.wgsl#L1-L44); rigid_constant.wgsl:1–5.
- **G7 — Exterior region/admission:** [rtgi/exterior.rs:28–89](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/crates/mundus-viewer/src/rtgi/exterior.rs#L28-L89), advance 184–247, update 300–523; [rtgi/mod.rs:303–491](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/crates/mundus-viewer/src/rtgi/mod.rs#L303-L491).
- **G8 — Depth receiver:** [rtgi/receiver.rs:16–29](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/crates/mundus-viewer/src/rtgi/receiver.rs#L16-L29), ownership/age 77–165.
- **G9 — Binding proof:** [rtgi/view.rs:85–105](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/crates/mundus-viewer/src/rtgi/view.rs#L85-L105), observe 176–241.
- **G10 — Grass qualification and retirement:** [rtgi/grass.rs:149–245](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/crates/mundus-viewer/src/rtgi/grass.rs#L149-L245); albedo.rs:107–134 suppress_stale_volume.
- **G11 — Feedback GPU batching:** [rtgi/gpu/batches.rs:77–159](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/crates/mundus-viewer/src/rtgi/gpu/batches.rs#L77-L159).
- **G12 — Terrain identities/memory:** [terrain/ray.rs:19–183](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/crates/mundus-viewer/src/terrain/ray.rs#L19-L183).
- **G13 — Independent environment account:** [rtgi/environment.rs:9–80](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/crates/mundus-viewer/src/rtgi/environment.rs#L9-L80); independent ray-proof account stream/ray_draws.rs:339–412.
- **G14 — Current raster guard:** [stream/ray_draws.rs:86–134](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/crates/mundus-viewer/src/stream/ray_draws.rs#L86-L134), preparation 451–499; stream/placement_pages.rs:47–64 and 199–214.
- **G15 — Raster lighting composition:** [vendor/bevy_pbr/src/render/pbr_functions.wesl:683–755](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/vendor/bevy_pbr/src/render/pbr_functions.wesl#L683-L755); [Wilderness terrain.wesl:574–605](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/vendor/bevy_wilderness/src/terrain.wesl#L574-L605).
- **G16 — Packed far-sun continuation:** [rtgi/horizon.rs:8–75](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/crates/mundus-viewer/src/rtgi/horizon.rs#L8-L75).

- **R1 — Main view/water setup:** [render.rs:203–268](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/crates/mundus-viewer/src/render.rs#L203-L268); [environment.rs:163–199](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/crates/mundus-viewer/src/environment.rs#L163-L199); main.rs:600.
- **R2 — Water hooks/shader:** [vendor/bevy_water/src/water/material.rs:129–156](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/vendor/bevy_water/src/water/material.rs#L129-L156); [water_fragment.wesl:58–140](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/vendor/bevy_water/src/shaders/water_fragment.wesl#L58-L140).
- **R3 — SSR requirements/settings:** [vendor/bevy_pbr/src/ssr/mod.rs:52–136](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/vendor/bevy_pbr/src/ssr/mod.rs#L52-L136).
- **R4 — Environment semantics:** [vendor/bevy_pbr/src/light_probe/environment_map.rs:1–36](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/vendor/bevy_pbr/src/light_probe/environment_map.rs#L1-L36).
- **R5 — Local probe/parallax/mips:** [vendor/bevy_pbr/src/light_probe/environment_map.wesl:142–213](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/vendor/bevy_pbr/src/light_probe/environment_map.wesl#L142-L213).
- **R6 — Filtering is not capture:** [vendor/bevy_pbr/src/light_probe/generate.rs:1–57](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/vendor/bevy_pbr/src/light_probe/generate.rs#L1-L57), generation from source cube at 922–980.

- **V1 — Separate shadow-ceiling representation:** [vendor/bevy_wilderness/src/sun_shadow.rs:1–47](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/vendor/bevy_wilderness/src/sun_shadow.rs#L1-L47); sun_shadow.wesl:27–81.
- **V2 — Streamed terrain bypasses extra ceiling:** [vendor/bevy_wilderness/src/terrain.wesl:523–537](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/vendor/bevy_wilderness/src/terrain.wesl#L523-L537), 870–891.
- **V3 — Fog activation/extraction:** [vendor/bevy_pbr/src/volumetric_fog/render.rs:239–280](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/vendor/bevy_pbr/src/volumetric_fog/render.rs#L239-L280).
- **V4 — Actual shadowed volumetric shader:** [volumetric_fog.wesl:221–429](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/vendor/bevy_pbr/src/volumetric_fog/volumetric_fog.wesl#L221-L429). Compare stale directional-only prose in volumetric_fog/mod.rs:9–16.
- **V5 — Analytic height fog:** [vendor/bevy_wilderness/src/height_fog.rs:1–60](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/vendor/bevy_wilderness/src/height_fog.rs#L1-L60); fog_functions.wesl:40–98.
- **V6 — Atmosphere setup/aerial view:** render.rs:225–240; [vendor/bevy_pbr/src/atmosphere/aerial_view_lut.wesl:27–62](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/vendor/bevy_pbr/src/atmosphere/aerial_view_lut.wesl#L27-L62).
- **V7 — Atmosphere sunlight visibility:** [vendor/bevy_pbr/src/atmosphere/functions.wesl:195–220](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/vendor/bevy_pbr/src/atmosphere/functions.wesl#L195-L220).

- **T1 — Aggregate graph timing:** [render/gpu_frame_timing.rs:243–252](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/crates/mundus-viewer/src/render/gpu_frame_timing.rs#L243-L252), encoders 342–406.
- **T2 — Filter ordering:** [vendor/bevy_pbr/src/light_probe/generate.rs:145–155](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/vendor/bevy_pbr/src/light_probe/generate.rs#L145-L155).
- **T3 — RTGI graph ordering:** [rtgi/mod.rs:254–264](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/crates/mundus-viewer/src/rtgi/mod.rs#L254-L264).
- **T4 — Command-buffer ordering:** [vendor/bevy_render/src/renderer/render_context.rs:52–78](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/vendor/bevy_render/src/renderer/render_context.rs#L52-L78), 114–147 and 205–224; renderer/mod.rs:50–76.
- **D1 — Historical fixture status, not main activation:** [docs/goals/tamriel/STATE.md:9931–9942](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/docs/goals/tamriel/STATE.md#L9931-L9942). Recorded main-era native GI evidence at 9599–9659 distinguishes lit atlas binding from visible receiver contribution and moving-field publication.

## 8. Verification performed

- Read repository engineering/data/version instructions and exact viewer dependency pins.
- Traced configuration → source admission → CPU data preparation → BLAS/TLAS → GPU compute → receipt → publication → raster lookup.
- Read water material/shader and main camera construction, Bevy SSR/environment-filtering paths, Wilderness sun/fog paths, and actual volumetric/atmosphere shader visibility.
- Cross-checked aggregate timer scope against environment filtering order, RTGI system order, and pending command-buffer behavior.
- Validated saved source bytes against pinned Git blob SHA values; SOURCE_MANIFEST.json lists results.
- Did not run optional tests or performance workloads: source audit and artifact preparation were the authorized task.

