# Frame diagnostics

Build `mundus-viewer` with `--features render-debug` to enable these views. The
installed Editor starts in **Live scene**. Use **View** to open a frame,
surface, lighting, geometry or open-world channel, or compare channels in
tiles. The main viewport retains camera controls in image views. An
unavailable channel leaves the world visible and explains its state. A
failed request has bounded automatic retries and a **Retry View** action.

Final, Linear depth and Instance ID follow the current camera. Final on its
own uses the ordinary completed scene. In Compare, Final and the other current
views sample the existing main-eye attachments into a GPU texture at the
physical tile size on each render, before egui composes the viewport. The raw
cursor sample travels separately and names its sampled frame.

Other image views retain the last valid texture while a refresh is in flight.
A retained tile reports the render frame and camera of that image. An
acknowledged unavailable source restores the live scene and is checked once
a second. Only failed or lost requests use the bounded retry limit. Image
refreshes target 100 ms, open-world tables 220 ms, and selected vertex views
350 ms. Compare reports a shared MainEye frame when every displayed tile has
the same retained main-eye source. Individual tiles report their own
availability and source, including retained light-space depth and mirror
exports. Live scene schedules no View passes or readbacks.

Hover a channel to see its raw value and placement key. Compare probes use
the physical output cell center and prefer the lower texel on an exact tie.
**Shift+P** pins the
channel and pixel. The viewport marks the pin and **Clear probe** releases it.
For a cascade or mirror the pin records the actual source plane and texel.
A switch to a different View, viewport, eye, space or selected source clears
the pin. The separate **P** shortcut pins a Main LOD group.

**Save frame capture** samples the next available frame and saves its images
and raw probe receipts under `Screenshots/render-debug`. It can run from
Live scene (Final frame), a channel, or a comparison. It uses the pinned
probe or last hovered pixel. The JSON `editor_probe` records the originating
channel, raw viewport/target coordinate or producer texel, and the displayed
frame when the point was chosen. Each control records where the new capture
actually sampled. An expanded vertex marker records both the raw anchor
(`viewport_pixel` and `target_pixel`) and the nearest covered position in the diagnostic image
(`sample_viewport_pixel` and `sample_target_pixel`). The `raster_pixel`
identifies the actual attachment texel, including when the main pass renders
at a different resolution. If the producer
plane changed, the control reports it as uncovered. The selected-geometry receipt names the published placement or authored
preview sampled. A selection change before the new raster invalidates the save.

Development Game can take a capture with F9 after a launch with
`--render-debug-runtime Screenshots/Diagnostics`. Set the available channels at
launch. With `--headless`, a runtime capture is requested once at readiness.
A one-shot capture waits for the main view to be ready and exits:

```text
Game.exe --headless --render-debug Screenshots/Diagnostics --render-debug-modes final,depth,id,ao --render-debug-depth 0,50 --render-debug-pixel 525,405
```

Add `--editor-browse` to use the installed Editor's actual viewport and a preset
profile. The optional pixel argument is repeatable and uses coordinates relative
to the physical viewport with its origin at the top left. Explicit pixels sample
the exact raster coordinate, including on expanded vertex markers. The default
control is the center pixel. The default channels are the four in the example. The
default depth visualization spans 0 to 50 metres. Installed output paths are
relative to the install unless given as absolute paths inside it.

Each capture writes one directory containing a PNG per mode, the captioned
`tiles.png` for batches, and `frame.json`. Each PNG carries its receipt in
the UTF-8 `MundusFrame` text chunk. The receipts record camera identity,
pose and projection, physical target, viewport, main-pass and image sizes,
source render frames, availability, scale, and raw control samples.
Camera matrices use column-major order. Tile offsets identify the start
of each unmodified image below its caption.

The [24-channel contract matrix](channels.md) defines the sources, scope, zero
values and availability. The View menu uses those contracts as hover help
and each export includes the corresponding row. Raw depth and ID use the main
opaque texel. Current placement publication and prepass ownership qualify the
visible key. With Vertex color's private raster and Overdraw's aggregate,
the visible key is only contextual. It appears as "Visible main surface" in
the probe and as `main_surface_placement_key` in JSON, with a null
`placement_key`. The diagnostic ID classification leaves normal Editor
picking unchanged.

**Display range** sets the near and far depth in metres, with presets for
interior and exterior distances. Triangle density uses main-pass px⁻².
Overdraw counts layers per main-pass pixel, with no single owner. Both use a
logarithmic display from black at zero to white at the editable limit. The
pinned probe retains its pixel during range changes. The export records the
display endpoints and whether a raw control falls at or beyond them. Each
mode keeps its original measurement precision.

### Surface and lighting channels

Use **Compare surface tiles** for four material channels and **Compare lighting
tiles** for the four lighting channels. Select either normal individually.
Command-line batches can mix any channels on a single frame.

The deferred draw decodes quantized base color, roughness, metallic and
material normal from the current G-buffer. Its unlit path decodes base color
from RGB9E5. Irradiance coverage records the actual bound atlas layout and
missing-image slots. Runtime generation, entity, physical slot and intensity
require a binding match. Single-image layouts use physical slot zero.
Directional visibility reports the selected zero-based light index, primary
cascade and next-cascade blend weight where cascades were sampled.

Normal components encode as `0.5 + 0.5*N` in the PNG. The light maps visualize
the exposure-scaled terms with `x/(1+x)` followed by sRGB encoding. Controls and
the PNG receipt preserve raw values and record the display encoding. The
directional map expresses visibility in grayscale, with cascade selection and
visibility source in the control sample. Lights that only use point, spot or
contact shadows do not provide this directional map.

Standard deferred opaque and masked fragments supply these channels. Surface
coverage requires the actual deferred lighting ID, matching current main
opaque depth, and unambiguous ownership at a portal aperture. Sky, forward-only
opaque writes, aperture ties and unlit PBR lighting are distinguished under
the cursor. The map describes the opaque producer under any later transparent
composition. Mundus opts individual stock draws into deferred rendering and currently
queues grass forward. Its blades provide geometry and opaque depth. The blade
bridge also supports a global deferred default. A blade that writes the
deferred lighting pass ID can supply its actual packed material and lighting
values. An unconfigured irradiance-volume source reports disabled.
Missing bound runtime data reports pending.

The requested surface and lighting values are written by a temporary pipeline
variant of the ordinary deferred light draw. The variant reuses its G-buffer,
light, shadow and probe bindings. No mesh or lighting replay is needed. It
writes only selected fields into a view-sized buffer after checking the actual
deferred pass ID. For streamed Wilderness terrain, one request-scoped replay
evaluates the same material input as the ordinary forward fragment, including
the far-grass tint where applicable. It reuses the prepared draw and matches
main opaque depth. The material normal comes from that input. Geometric
normal uses the center and four neighbors of a recognized depth producer,
rejecting borders, aperture ambiguity and inconsistent opposite slopes.
In a mixed view, a Wilderness source failure is shown beside the usable
deferred tile and recorded under `terrain_source_availability`. Unsupported
device layout, storage size or failed specialization leave the ordinary
light draw active. The ordinary pipeline and scene geometry are also
used when a diagnostic request is absent.

The CPU visualizations distinguish uncovered pixels from ready values. A
nonready channel reports a reason and shows a status pattern. An unassociated
ID retains its raw tag. Clear-depth AO is checkerboard and may retain the
neutral resolve value in the control. Lighting settings govern whether AO
runs. The control records the attachment texel used by the lighting fragment,
including when physical viewport and main-pass sizes differ.

Exact capture uses a single bounded asynchronous readback of the active
main eye. The renderer samples its attachments after postprocessing and
leaves the view target untouched. Current-camera display does not allocate a
full raw sample plane or wait for the probe. Retained display refresh allows
one capture in flight. Device storage limits can make full-resolution capture
unavailable. An explicit Game session requesting instance IDs
prepares the existing packed model row tags at normal placement publication,
then enables the ID attachment only for its captures. Installed Editor
already uses that attachment for picking. A Game launch without a diagnostic
request does not install the diagnostic capture systems, allocate their GPU
buffers, enable the ID attachment, or prepare the diagnostic row tags.


The Editor retains spatial overlay vertex and index buffers while their ordered
projected edges and tile size match. The egui callback draws those buffers at
the map's layer. Pointer hit-testing still uses the current report's projected
map, and the selected outline is drawn above the retained bounds.

### Geometry channels

Use **Compare geometry tiles** for same-frame wireframe, vertex color,
triangle density and overdraw. The two selected point views are available
individually and in arbitrary command-line batches.

| Channel | Control value and raster scope |
| --- | --- |
| `wireframe` | An edge within one main-pass pixel on the visible side of a submitted triangle. A sample is 1 on an edge, 0 in a covered interior, and uncovered when no supported triangle matches primary opaque depth. Nonperspective fragment barycentrics are required. |
| `vertices` | A one-pixel point for each admitted vertex reference of the selected placement's currently submitted mesh parts. Controls give the producer's float32 world position in metres. Shared indices can land on the same pixel. |
| `vertex-normals` | The world-space mesh normal at a selected vertex point, including the stock vertex decoder and normal transform. Color encodes XYZ as `0.5 + 0.5*N`. The probe distinguishes a missing attribute from an uncovered or invalid sample. |
| `vertex-color` | Perspective-interpolated linear mesh RGBA of the nearest supported replay triangle before PBR material or texture modulation. Coverage has its own attachment, preserving black and zero alpha. A covered triangle without a vertex color attribute is marked Missing attribute. JSON gives raster-hit, value-available and missing-attribute pixel counts. |
| `triangle-density` | Reciprocal area in main-pass pixels squared of a supported triangle matching current primary opaque depth. With affine barycentrics `b`, the value is `2 * abs(det(dFdx(b.xy), dFdy(b.xy)))`. An affine triangle spanning 100 square pixels reports 0.01. Geometry leaving the viewport is measured using the raster gradient of the submitted triangle; the image exposes only pixels covered inside the viewport. The source requires nonperspective fragment barycentrics. |
| `overdraw` | Number of clipped, face-culled, alpha-tested, visibility-dithered primary triangle samples at the main-pass pixel, accumulated with no depth test. An opaque triangle behind another adds a sample wherever it also covers the pixel. A clear pixel reports zero. The additive target counts exactly below its stated float precision limit. A value at the limit is a lower bound. |

The replays write private color targets. Wireframe, triangle density and
overdraw use the primary opaque and masked StandardMaterial submissions,
streamed Wilderness terrain and the visible blade draw. They reuse the
prepared vertex and index buffers, terrain sample textures, geometry
choices, transforms, mask and cull policy, packed static visible rows,
counted indirect arguments, direct fallback and regional forest lease
ranges. Grass uses the camera's prepared forward or deferred phase item
with its ordinary deformation bindings and current GPU indirect arguments.
The terrain residency channel identifies actual fine, coarse and overview
terrain submissions for the same frame.

Wireframe and triangle density test filled triangle samples against the
current main-eye depth, with depth writes disabled. An unsupported opaque
foreground with nearer depth hides supported geometry behind it. Exact
coincident-depth surfaces cannot be distinguished by depth equality. The
receipt counts visible raster samples by producer and reports wire edge
pixels separately. Vertex color keeps private reverse-Z depth among
supported mesh producers. The output maps the physical viewport to nearest
main-pass samples when render resolution differs.

The two selected point views use the same published placement parts and
relative packed rows as the Editor outline. They render just those rows with
the prepared vertex deformation and clip transform. Point replays ignore
face culling, alpha mask, visibility dither and scene occlusion so hidden
vertices can be inspected. When more than one selected point lands on the
same pixel, the private reverse-Z depth selects one. Images draw a small
marker around sparse captured points for legibility. The image and Editor cursor
choose the nearest raw point, with ties going to the earliest point in row-major
order. CLI controls use their exact requested
pixel. In installed headless
Editor, `--render-debug-placement PACKAGE:0xID` selects via the same stable-key
lookup used by the Editor's placement browser. Their receipts identify the
published model row, source mesh and submitted mesh for each drawn part. The Editor resolves expanded marker ownership on the GPU. Its sparse probe
reads the raw value and the winning viewport coordinate together, so its
expanded marker hit matches the displayed point. Save and explicit CLI
captures keep their full-resolution selected raster.

Transparent, transmissive, water, sky and other custom materials do not
contribute dedicated samples. The visible geometry modes are scoped to
opaque depth, including where a transparent layer colors a supported
opaque surface. A forest or HLOD representation contributes
where the main eye submits it as a supported StandardMaterial triangle list,
with the attributes present in that representation. A regional aggregate
covers many placements, so it only contributes to the whole-view modes.
The replay follows the main eye; its scope excludes shadow, reflection and
portal-eye geometry. Geometry derived from supported
stock skinning and morph shaders uses their current vertex outputs. Missing,
compiling and unsupported sources receive reasons. Command counts describe
the recorded direct commands and indirect **calls**. The indexed indirect
counter isolates single indexed indirect calls from counted batches. The static scene route
explains the device or view status when counted runs are absent. The resulting raster
coverage describes contributing output pixels. The two quantities have
different scopes.

In the installed headless Editor proof runner, a first
`{"action":"omit_main_eye_grass"}` step marks only the main eye with
`NoGrass` from startup. Follow it with a `pause` while a bounded CLI
geometry capture finishes. This isolates physical blades for a matched
capture and leaves terrain shading and profile quality inputs intact.

`--render-debug-timing` opts into existing GPU timestamp recording and tags
the exact capture submission, including the named diagnostic replay and
readback spans. The receipt contains raw ticks, period and availability.
Inspect the individual span's status before computing a duration. Each
geometry replay also reports CPU elapsed microseconds for target allocation,
specialization lookup and command encoding. The replay appears as a CPU
trace span in a Tracy-enabled run. For an ordinary control, use a separate
`MUNDUS_CAPTURE_RENDER_GRAPH=1 --capture-spawn` session at the same camera and
effective quality settings. Compare ordinary pass paths and elapsed times
with matching native scopes, and report additional replay/readback costs
separately. A missing timestamp leaves that cost unknown.

### Open-world submissions and terrain

Open **View**, then **Open world**, to see the Main LOD and Terrain
residency maps. Hover a group or a page edge for the current submission or
binding. With the pointer over a group, press **P** to follow its source mesh
and world bounds as the camera moves. Press **P** again to clear the pin.
Use **Show submission table** in **View** for the detailed rows. The
directional table offers a physical cascade selector. **Compare open-world
tiles** shows the channels for a single captured viewport.

Both maps use the same frame's neutral final image. Main LOD distinguishes
zero tracked calls, issued calls without mappable bounds, and mapped groups.
The coverage line counts reported groups separately from native draw and
indirect calls. It names unproved geometry or instance rows, clipped or tiny
bounds, and incomplete command coverage. An indirect call can issue without
producing any effective draws.

A bracket describes a conservative submitted group. Use **Instance ID**
to inspect the visible pixel. A stock singleton needs the actual rigid vertex
pipeline, positions and index domain certified for the current upload, and
its owning instance transform. Regional HLOD requires a matching submitted
storage owner, emitted mesh, index count and packet generation. The terrain
outlines describe resident page bounds. The style distinguishes submitted
fine, coarse and overview pages, submitted coarse with a matching pending
fine successor, a bound page without a confirmed draw, and reusable unbound
allocations. A border can cross nearer scene geometry.

The JSON sidecar records observed commands, page bindings, pending successors
and omissions. When the same capture includes Instance ID, map controls report
the visible placement as context in `main_surface_placement_key`. Map marks link
to the corresponding rows. Coordinates are
normalized to the producer viewport with a top-left origin. The PNG and its
metadata share that legend and frame. Include **Linear depth** in a capture
for ordinary surface depth.

| Channel | Scope |
| --- | --- |
| `main-lod` | Actual opaque and G-buffer mesh commands in the selected main view. Rows identify the source binding, emitted mesh, known resident tiers, and regional lease frontier and generation. |
| `shadow-lod` | Current directional caster draws and private forest proxy products, indexed by light, physical atlas layer and cascade. Retained or restored layers carry the source render frame. A depth seed identifies its generation and groups separately from current residual raster. |
| `reflection-lod` | Geometry of the linked native mirror, its projection and reciprocal link generation. A current export must issue before the selected eye's capture and match the receiver's export binding. SSR samples the main view. A private compact donor has separate ownership and does not provide these mirror receipts. |
| `terrain-residency` | Coarse, fine and overview allocations in the selected room. The table distinguishes active binding, hidden binding, reusable unbound allocations, and pending near work. A raster receipt requires the submitted entity and mesh to match the page's extracted binding. |

Rows represent admitted commands without pixel coverage. A counted main-view
run supplies the GPU argument count, compacted instance rows and index
references from its actual indirect arguments. The reader copies the recorded
draw ranges into one bounded staging buffer and verifies each command against
its source job. The counted row span addresses the compacted output, while a
direct row span addresses that command's bound instance buffer. Budget-excluded,
failed and ambiguous copies carry reasons. Ordinary GPU batches carry a
representative entity for their command. Proxy draws carry the storage entity
of their own model. The same-frame main/shadow comparison requires a common
individually owned instance or stock static model with the same source mesh.
It counts different emitted mesh handles. Equal handles may refer to different
compact, paired-card or stock index data. Terrain raster joins require
individual entity ownership and the page's physical indexed mesh.
Generic stock GPU-preprocessed indirect and uninstrumented custom commands
can appear in pass totals without an attributed mesh row. A directional or
terrain owner can have zero current submitted rows. An inactive source,
retained result and unavailable producer are reported independently.

A request temporarily enables collection at the ordinary draw call sites.
Both spatial channels reuse one scene image. Editor previews use the shared
double-buffered display textures with no scene pixel staging readback. A
headless capture maps the final pixels once. The counted-argument staging
receipt records its map, copy and byte counts. The geometry maps add no
scene replay and run only on a spatial request.

## Verification

The [RTGI Wall](../../../../../docs/lighting/validation/gi/WALL.md) pack
provides a deferred receiver in and out of the volume. At 1280×720, sample
`640,360` and `160,360` with
`--render-debug-modes final,depth,base-color,geometric-normal,shading-normal,direct,indirect,gi-coverage,shadow`.
Keep the source, pose, raster settings and coverage active for a matched
normal/muted pair. The existing pre-DLAA HDR probe can check the exposed
indirect-light difference in separate captures.

#### Caster depth and reflection producers

Choose **Directional caster LOD** and use the light and cascade selector
beside View. It identifies the light entity, cascade number and physical
layer in the main eye's bound atlas. The image is that layer's light-space
reverse-Z depth. Darker covered texels are farther from the light. Blue
brackets identify separately confirmed groups of that atlas layer, and its
coverage states which current groups could be mapped. Authored compact
caster bounds require the validated mesh envelope and the exact submitted
model binding and range. The **Directional
shadow visibility** channel shows the receiving PBR surface.
When a current caster and the main eye issue different mesh handles for the
same source, the tile gives both handles, tiers and index counts. Amber
callouts identify its projected bounds. In **Compare open-world tiles**,
the Main and caster tiles mark the same source in their own projections
when both display the same captured frame.

Retained and restored layers list their original source frame. Their
historical depth is shown without current caster rows on its behalf.
Seeded depth lists the seed generation alongside the current residual draws.
Use **Show submission table** or the JSON export for detailed draw receipts.

**Planar reflection geometry** displays the reciprocal mirror export's
opaque RGB. The probe reports linear RGB and that camera's opaque depth
in metres at the sampled texel. The receipt includes the mirror's viewport,
transform, projection, receiving eye, link generation and source frame.
**SSR main-eye donor** displays the bound input to water SSR. Its probe
reports the donor's RGB and current opaque depth. The title and receipt
identify the source frame and the previous candidate frame if the export
can reproject radiance. Candidate use varies by texel. Individual water
pixels can sample different positions or fall back when a screen ray misses.

Both producer views reuse the actual render pass results. They sample
one attachment only on request, preserving its aspect ratio. The live
preview has no full-image CPU readback. With a cursor over the preview
it copies only the sampled texel value, plus the independent counted
geometry staging scope when applicable. Missing sources leave the live
scene visible and report the reason.

For a mixed capture of a settled installed viewport use:

```text
Game.exe --headless --editor-browse --render-debug Screenshots/OpenWorld --render-debug-modes final,depth,main-lod,shadow-lod,reflection-lod,screen-reflection-source,terrain-residency --render-debug-shadow-layer 1
```

Choose the physical layer indicated by the native selector or omit the
option to use the first observed layer. The PNG and JSON use the same
source frame and legend. Producer control coordinates identify the
respective attachment texel. Keep the camera, mounted content, cache
recipe and effective quality fixed when measuring diagnostic cost.

Run [verify_render_diagnostics.py](../../../../../tools/verify_render_diagnostics.py)
with the feature-enabled Game binary and a packed Portal Lab install. The
fixture's observatory spawn is `[-5.35, 1.65, -2.1]` facing east. Its effective
placement profile contains the obelisk `mundus.base:0x4` and near column
`mundus.base:0xb`. Use the fixture recipe in
[verify_editor_workbench.py](../../../../../tools/verify_editor_workbench.py)
to build that profile. The verifier copies the install, captures the actual
Game and Editor targets, opens the Editor menu through its headless egui
route, and compares ambient visibility to the original producer readback.
Its optional portal fixture uses a coplanar box, a courtyard spawn at z=4,
and an admitted observatory portal. An optional foreground fixture moves the
same box 0.2 m toward the camera.

```text
python -B tools/verify_render_diagnostics.py OUTPUT --feature FEATURE/Game.exe --plain PLAIN/Game.exe --fixture OBSERVATORY_INSTALL --portal-tie-fixture PORTAL_INSTALL --portal-foreground-fixture FOREGROUND_INSTALL
```

With a feature-off binary, the verifier compares completed ordinary Game
screenshots at matching quality. It sets `MUNDUS_CAPTURE_RENDER_GRAPH=1`
for both `--capture-spawn` runs to collect the recorder spans, opaque
queues, and ID attachment presence from the submission. This flag enables
only the screenshot observation, including its timestamp readback.
Both runs settle at the same authored spawn. The verifier retains screenshots
and receipts for up to four pairs if the timestamp recorder saturates or
the submitted camera count, shadow spans, or opaque queues differ. An
eligible pair must have identical span paths and pixels.
