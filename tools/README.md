# Asset preparation and capture verification

Run Python tools from the repository root. Use Python 3.11 or later. Install Pillow for image checks and NumPy for atmosphere and VBAO checks. Use the Python bundled with Blender for asset generation. The PowerShell capture launchers use Windows native viewer binaries and their declared fixture inputs. Keep raw captures and locally cooked data under the ignored `artifacts/` and `local-data/` directories.

GPU frame, terrain route and pixel-picking checks use the headless Vulkan renderer by default. The shared launcher adds `--headless`, enforces a timeout and records the child exit status. Windows runs include a passive audit for top-level HWND creation and foreground events from process start through exit. The audit combines event hooks with live window enumeration. Windows events whose HWND and previously unseen event thread are already gone cannot be attributed. An Image-target capture has GPU frame data. Display intervals require an explicit windowed PresentMon session.

```powershell
python -B tools/gpu_capture.py artifacts/headless-terrain.log -- target/release/mundus-viewer.exe --loose data/portal-lab --editor local-data/headless-edits --terrain-edit-route artifacts/headless-terrain
python -B tools/verify_portal_lab_terrain_edit.py artifacts/headless-terrain
```

For the Portal Lab Records proof, build the release hosts and the VFS pack publisher. Use a fresh output directory and complete the three phases in order. The spatial phase uses a separate packed fixture with a control room and preserves per-room startup receipts. The native phase captures installed Game, Editor records transactions and individual viewport picks. Build the allocation probe separately when running the cost comparison. The placement replay consumes the previously accepted Coastal fixture. [Placement fixture inputs](../crates/mundus-world/examples/README.md)

```powershell
cargo build --locked --release -j 2 -p mundus-viewer -p mundus-cook -p mundus-vfs
python -B tools/verify_records_slice.py prepare artifacts/records-proof
python -B tools/verify_records_slice.py spatial artifacts/records-proof
python -B tools/verify_records_slice.py native artifacts/records-proof
python -B tools/verify_records_extensions.py artifacts/records-extensions
cargo build --locked --release -j 2 -p mundus-game --example record_cost
python -B tools/bench/measure_records.py artifacts/records-proof/install artifacts/records-cost
python -B tools/bench/check_placement_lookup.py --viewer target/release/mundus-viewer.exe --output artifacts/records-placement-check
```

Run the Records cost probe outside builds and native captures. For comparison, pass a second probe built against the same schemas with `--baseline-probe`. The alternating subprocesses share the exact same MREC inputs. Load timing starts before MREC reads. Steady-state loops measure distinct-key borrowed access, a prepared scalar lookup, a game DTO and an owned authoring value separately. Each result includes allocation counts and SHA-256 for the probes and inputs.

To replay inputs of the same schema generation, use `--inputs` to select the original measurement directory and `--probe` to select the executable. That directory contains `portal` and `synthetic` subdirectories. Both have Core and Game MREC and the synthetic input with additional definitions includes `Data/Mods/RecordsBenchmark/Records.mrec`. Keep the original installation asset pack for native catalogue preparation.

The [Model and Image verifier](verify_resource_registration.py) installs an unchanged Portal Lab world with two registered GLBs and an asset-only replacer. On a Vulkan-capable Windows host, it captures Game and Editor before and after a one-pixel RGB edit, then checks warm reuse, a file-only Model replacement and removal of the replacer. The proof records matching loose and packed screenshots, shared texture binding, measured read and GPU-ready telemetry, and startup receipts for resource preparation, pages and compact casters.

```powershell
cargo build --locked --release -j 2 -p mundus-viewer -p mundus-cook -p mundus-vfs
python -B tools/verify_resource_registration.py artifacts/resource-registration
```

The [named material slot verifier](verify_named_material_slots.py) gives two Portal Lab bases one GLB with opaque bark and cutout leaves. A slot-specific override changes the leaves of just one base. The verifier checks the same named binding after the GLB reorders primitives and materials, separates a one-pixel repaint from a structural Texture link change, and verifies GPU pixel picks on the trunk, crown and cutout in installed Editor. Game and Editor run on the loose and packed variants with the same base world and capture settings.

```powershell
python -B tools/verify_named_material_slots.py artifacts/named-material-slots
```

The [stable placement move verifier](verify_stable_placement_move.py) applies independent placement sections to the Portal Lab obelisk. It checks both package orders, removal, disablement and missing keys in Game and Editor with loose and packed inputs. It matches the actual locator bucket rows to the effective page bodies, follows the object through room admission and eviction, and submits a pixel at the moved placement in installed Editor.

```powershell
python -B tools/verify_stable_placement_move.py artifacts/stable-placement-move
```

The [installed Placement history verifier](verify_editor_placement_history.py)
uses the same fixture to exercise the inspection handlers in headless Editor.
It records the GPU selection, placement history before room admission and after
eviction, filter and Records navigation, room and publication counters, and
source hashes for loose and packed profiles.

```powershell
python -B tools/verify_editor_placement_history.py artifacts/editor-placement-history
```

The [installed Placement editing verifier](verify_editor_placement_edit.py)
uses fresh loose and packed installations. It sends a press, moves and a
release through the same viewport handler as a mouse, exercises Cancel,
Undo and Redo, and compares author bytes, Game lookup addresses, effective
page payloads and physical publication on covered and winning saves.

```powershell
python -B tools/verify_editor_placement_edit.py artifacts/editor-placement-edit
```

The [selection outline verifier](verify_editor_outline.py) captures the same
camera before and after a GPU pick in loose and packed installations. It checks
open and occluded edges, shared model instances and mask holes, the live edit
preview, and the draw and publication counters.

```powershell
python -B tools/verify_editor_outline.py artifacts/editor-outline-proof
```

The [installed workbench verifier](verify_editor_workbench.py) selects Portal
Lab's winning B placement on the GPU, resizes the composed image at 125% egui
scale, and checks the physical viewport boundaries. It uses the workbench
buttons to open A, switch inspector tools, drag its handle, undo, redo, and
return to B. The script also captures the placement pose controls at 960×600
and 150% scale. It saves no-HWND screenshots and checks world reuse.

```powershell
python -B tools/verify_editor_workbench.py artifacts/editor-workbench --binaries target/release
```

The [installed Records workspace verifier](verify_editor_records_workspace.py)
uses ordinary egui click, text and wheel events in two independent Portal Lab
installs. One mounts 60 packages with three versions of the selected weapon.
The other follows a long Put/Remove/Put chain and checks pinned comparison
geometry after scrolling both axes. The sparse route also checks the Late
editor cell and copy commands at 960×600 and 150% scaling. The verifier
audits its headless GPU runs and checks the admitted World state across
Records navigation.

```powershell
python -B tools/verify_editor_records_workspace.py artifacts/editor-records-workspace --binaries target/release
```

Pass `--case asset` for the installed asset-only replacer scenario. It compares
the visible Image and Model file provider and path with the record winner.


The [installed portal graph verifier](verify_installed_portal_graph.py) installs the [Gallery Annex package](../data/portal-lab-interior-mod/records/package.kdl) alongside an independent pose override. It checks the package's new Space, environment and Portal, then crosses the new edge in both directions in Game and Editor and uses the Editor viewport to select the original obelisk key. The proof compares physical page and locator changes against the stock observatory, checks that disabling the package restores the pose override, and selects the package's second World and header through the installed profile. Both installed hosts exercise fully loose and packed inputs on a Vulkan-capable Windows host.

```powershell
python -B tools/verify_installed_portal_graph.py artifacts/installed-portal-graph
```

The [installed terrain mod verifier](verify_installed_terrain_mods.py) saves independent height and paint edits through the installed Editor's ordinary brush and history. It opens the saved packages in Game and Editor as loose and packed inputs, swaps the package order, disables each contribution, and resolves a separate same-channel conflict. It inspects actual fine page bodies on the shared terrain seams and preserves the Vulkan image captures and Windows desktop audits.

```powershell
python -B tools/verify_installed_terrain_mods.py artifacts/installed-terrain-mods
```

The [installed Changes verifier](verify_editor_records_changes.py) uses the editor
widgets to edit Late while Smith is active, review unapplied input and applied
changes, publish selected MRECs, copy from historical versions, and resolve dirty
profile order. It records Game lookups, file hashes, headless desktop audits,
and captures of the four authored-presence labels.

```powershell
python -B tools/verify_editor_records_changes.py artifacts/editor-records-changes --binaries target/release
```

The [installed Editor profile verifier](verify_installed_editor_profiles.ps1) installs Portal Lab with two independent overrides and an asset-only dependent package. It drives the profile selector's action handlers, captures the headless egui screen, and compares actual Records winners across temporary, canceled, saved, and reopened sessions. It checks dependency rejection, a concurrent profile file change, and the published profile bytes.

\`\`\`powershell
cargo build --locked --release -j 2 -p mundus-viewer -p mundus-cook
./tools/verify_installed_editor_profiles.ps1 -Checkout . -Binaries target/release -Output artifacts/installed-editor-profiles
\`\`\`

| Work | Entry points |
| --- | --- |
| Records | [Portal Lab](verify_records_slice.py) captures Game frames with material, GPU, alpha-mode and schema-access receipts, plus the Editor save/reopen transaction. [Extension packages](verify_records_extensions.py) exercise new data types and components using fixed release binaries. [Independent reader](read_mrec.py) interprets MREC in Python. [Definition measurements](bench/measure_records.py) use identical MREC inputs and allocator boundaries on Portal Lab and a synthetic workload. |
| Reproducible scene assets | [Coastal props generator](build_coastal_highlands_assets.py) writes original props, textures and DCC metadata. |
| Traversal and residency | [Terrain flight](verify_terrain_flight.py) checks motion and coverage under the explicit terrain coverage control. [Frame timeline](verify_frame_timeline.py) joins CPU and GPU observations to original flight rows. [Terrain holds](analyze_terrain_holds.py) replays observed coverage and control holds against coarse publication. [Mesh pipeline](summarize_mesh_pipeline.py) summarizes worker concurrency and publication. |
| Terrain and editor | [Terrain overview](verify_terrain_overview.py) compares bounded overview against its disabled control. [Large terrain edit](verify_large_terrain_edit.py) checks projected edits, GPU lifecycle and atomic coverage changes. [Authoring residency](verify_authoring_residency.py) checks live, reopened and cooked editor content. |
| Editor viewport picking | [Editor capture](capture_editor_picking.py) records programmatic pixel picks, final PNGs and GPU receipts. The interactive mode records physical input and timing. [Picking verifier](verify_editor_picking.py) checks the Portal Lab packed overlap against analytically known depths and intersects selected Coastal tree IDs against their authored mesh levels. |
| Portal Lab | Run the `verify_portal_lab_*.py` checks on the corresponding viewer route. The [texture verifier](verify_portal_lab_textures.py) takes the generated `textures.csv` and checks mip ranges, shared GPU reservations, and exact image bindings. Pass `--limited` for the constrained texture route. |
| Memory pressure | [Adaptive memory](verify_adaptive_memory.py) checks matched game and editor pressure or standalone spawn captures. [Lighting memory](lighting_memory_ledger.py) joins post-submit allocator snapshots to route rows. Collect memory snapshots separately from timing runs. |
| Confirmed GPU work | [Lighting pass rows](verify_lighting_gpu_rows.py) checks RTGI and environment unions against one confirmed submit. [Lighting package ledger](lighting_package_ledger.py) joins route, timeline and view telemetry and reports observed per-component lower bounds. Its SQLite scan unions ordered intervals without holding the full trace in memory. [Shadow atlas attribution](verify_shadow_atlas_attribution.py) and [atomic overlay](verify_atomic_shadow_overlay.py) check physical command, camera and generation receipts on these captures. |
| Occlusion, contact and atmosphere | [Contact trace](verify_contact_trace_probe.py) checks flight and GPU submission receipts. [VBAO timing](analyze_vbao_timing.py) examines accepted slots. [Guide replay](replay_vbao_guides.py) reconstructs visibility from matched GPU guide tiles. [Atmosphere diffuse](verify_atmosphere_diffuse.py) compares cubemap integration. |
| Planar and forest shadows | [Planar C3 optics](verify_planar_c3_optics.py) joins standing captures to physical pass receipts. [Nested forests](verify_forest_nested_capture.py) compares stock and refined physical tiers. [Scoped alpha](verify_forest_scoped_alpha.py) checks primary-mask readbacks. |
| Display pacing and acquire | [PresentMon capture](presentmon_capture.py) supports starting PresentMon before the viewer or capturing a running viewer by PID. It verifies the expected PID and one swapchain, and cleans up its named ETW session on interruption or capture failure. [PresentMon summary](summarize_presentmon.py) reports displayed and application-present intervals separately. [Acquire summary](summarize_vulkan_acquire.py) reduces the `mundus_vk_acquire` phases of the Vulkan `wgpu-hal` fork. |

Use each verifier's CLI arguments or module docstring for its inputs. Launchers with `-CheckOnly` validate fixture inputs without starting the renderer. Native results must identify the binary, source, inputs, configuration and environment. Compare queue timestamps only within the same queue clock. The [benchmark recipes](../docs/benchmarks.md) define representative workloads. [Lighting fixtures](../docs/lighting/README.md)

Run the CPU verifier tests with `python -B -m unittest discover -s tools`. The suite exercises synthetic telemetry and image controls. Representative optical checks still need native readbacks.

Python fixture writers use `mundus-cook records-allocate <authoring-dir> <origin-package>` for stable keys and a predecessor receipt. They pass complete KDL to `mundus-cook records-write <authoring-dir> <predecessor>` on stdin. The cooker validates the package using seeded Core and Game descriptors, then atomically writes the canonical source. The usual world cook checks resource backing and geometry.

## Native Editor picking

Build the viewer and cooker with `cargo build --locked --release -j 2 -p mundus-viewer -p mundus-cook` and finish compilation before capturing. The default 3440×1440 Image capture submits physical viewport coordinates directly to the GPU picker. The Portal capture copies the checked-in authoring data into its output directory and inserts a two-instance overlap with known geometry. The Portal verifier checks both identities, direct opaque geometry and the source-plane portal depth. Use `--interactive` for a foreground Editor and physical Alt-click. This mode requires a display that fits the client. The verifier can read saved results from the original bounds picker with `--baseline`.

```powershell
$viewer = 'target/release/mundus-viewer.exe'
$cooker = 'target/release/mundus-cook.exe'
$revision = git rev-parse HEAD
python -B tools/capture_editor_picking.py portal artifacts/picking-portal --exe $viewer --cooker $cooker --revision $revision --config config/viewer.json --repeat 3 --settle 8
python -B tools/verify_editor_picking.py artifacts/picking-portal
```

For Coastal Highlands, use the authored mount and corresponding cooked Editor base with the Continental profile. Match quality settings, spawn, cache state and pixel schedule in both arms. Use `--interactive --presentmon` with PresentMon 2.6.0 to record a stationary display interval before the first click. Use `--repeat 0` with PresentMon to capture only that interval. The verifier reads accepted object bindings through the captured viewer's `--lookup-object` command and independently intersects mesh triangles for resolved forest IDs. Pass `--snapshot-effective-meshes` to preserve the vegetation catalogue and generated meshes. Use `--compare` with a verified baseline to report timings for clicks that resolved in both arms. The Windows capture requires `psutil` and Pillow. Coastal geometry checks also use NumPy.

```powershell
python -B tools/capture_editor_picking.py coastal artifacts/picking-coastal --exe $viewer --revision $revision --config config/viewer-coastal-continental.json --source local-data/fixtures/coastal/authoring --pack local-data/fixtures/coastal/world-pack --repeat 2 --settle 18
python -B tools/verify_editor_picking.py artifacts/picking-coastal
```

The interactive [picking lifecycle fixture](capture_editor_pick_lifecycle.py) checks known depths for an alpha-masked batch at two mesh LODs. It moves the selected packed instance through the Editor panel, verifies the saved placement and Undo/Redo, then crosses the portal in both directions and checks the pick in the reloaded room. Each click joins the rendered pixel, frame, depth and tag to the expected authoring row. A separate portal toggle verifies cancellation before a submitted GPU sample returns. The UI coordinates default to the 3440×1440 Editor at 100% scaling. Use `--calibrate` to capture the panel if the layout moves.

```powershell
python -B tools/capture_editor_pick_lifecycle.py artifacts/picking-lifecycle --interactive --exe $viewer --cooker $cooker --revision $revision
```

### Windowed checks

Use the Windows desktop for physical Alt-click, foreground and focus checks, physical F10, and actual frame presentation measurements with [PresentMon](presentmon_capture.py). The picking tools require `--interactive` for desktop input and foreground checks. The Records proof uses `native --interactive-f10` for the Game card. The pinned terrain contact and VBAO launchers accept `-Interactive` when an explicitly requested comparison needs a window target.


[Installed Records editing verification](verify_installed_records_editing.py)
installs Portal Lab and drives the Editor's headless commands for selective
package saves, field transfer, a separate patch and a new record. It records
Game weapon lookups, MREC exports, file hashes, publication failures, and
editor captures. Pass a release binary directory with `--binaries` and a new
artifact directory with `--output`.
