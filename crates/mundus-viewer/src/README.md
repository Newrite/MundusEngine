# Viewer source

[main.rs](main.rs) wires the Bevy application in startup order. It owns the
shared scene index and pilot state. [launch.rs](launch.rs) parses command-line
options and opens VFS mounts or the editor baseline. [config.rs](config.rs)
validates JSON and resolves launch settings before the world opens.
[config profiles](config/README.md)

[Installed Editor profiles](editor/profiles.rs) lists installed profile and
package metadata before world preparation. It resolves draft ordering with
Records. Open and Save validate the selected packages, World, registered
resources and native catalogue using the same preparation path as Game. The selector process hands off the in-memory profile to the
world host, so each Bevy app owns its own native event loop. Save publishes
the selected profile's package list. [Installed launch workflow](../../../docs/records-installation.md#choose-packages-in-the-installed-editor)

Packed Game startup uses [startup.rs](startup.rs) to sequence effective content,
far geometry preparation, placement preparation, cache validation, CPU
generation, catalogue publication, world initialization, and initial streaming.
The far geometry and placement stages include any repairs to their stores.
The held main eye waits for its selected working set and a completed final
output before gameplay starts. Windowed Game and Editor acknowledge the actual
present. The Editor's full-window UI composites over the main eye's shared color
image so the world remains part of that present.
GPU headless Game acknowledges completion of the final image write for the
qualified view and generation. [Main view output](main_view.rs) supplies the
camera's render target and the shared screenshot endpoint. Host and GPU
memory limits still apply while the gameplay publication deadlines are suspended.
Closing the Windows loading window cancels startup before world initialization,
including while preparation waits for a private catalogue lock. A contended
private placement or far-geometry publication reopens and validates the winning
catalogue against the same authored snapshot before startup proceeds.

[Records startup](records_host.rs) opens the installed profile and resolves its
selected World key. One accepted graph supplies spaces, environments and
portals to Game and Editor before the native catalogue and room pages are
prepared. WorldIndex v10 keeps the source geometry bindings. Added graph
rooms prepare their pages during startup. Material-only Editor previews reuse
the current graph and placement snapshot. The Editor checks the writable
package receipt before using that snapshot.

Use `--lookup-world` for the installed graph, `--lookup-placement-key
PACKAGE:0xID` for a package placement, and `--lookup-object PACKAGE:0xID` for
definition and surface bindings before room admission.
[Profiles and launch options](../../../docs/records-installation.md)

[The weapon definitions panel](game_definitions.rs) consumes the game module's typed records. Game reads the first card before room admission. F10 opens it, and an explicit Open resolves a card in the current resident snapshot. Use `--lookup-weapon PACKAGE:0xID` for pre-room receipts with the winner, reached native base and bytes read for the lookup.

## World and residency

- [placement_startup.rs](placement_startup.rs) resolves the packed placement
  authority and opens compatible derived product stores before room admission.
- [stream.rs](stream.rs) owns room roots, placement draws, and their publication
  and readiness. [Placement streaming](stream/README.md)
- [geometry.rs](geometry.rs) owns requested and prepared mesh LODs.
  [Mesh streaming](geometry/README.md)
- [texture.rs](texture.rs) owns mip-tail selection, staging, and texture reuse.
  [Texture streaming](texture/README.md)
- [terrain.rs](terrain.rs) owns bounded terrain admission and publication.
  [Terrain streaming and edits](terrain/README.md)
- [memory.rs](memory.rs) coordinates host and GPU pressure across resource
  owners. [Memory policy](memory/README.md)
- [residency.rs](residency.rs) provides measured VFS range reads that honor an
  existing reservation. [frame_budget.rs](frame_budget.rs) accounts for
  resumable work and carries overruns into later allowances.
- [grass.rs](grass.rs) builds page-owned grass fields from terrain and authored
  style data. [skin.rs](skin.rs) stages complete rigs and animates their joints.
- [forest_startup.rs](forest_startup.rs) installs prepared forest packet inputs.
  [forest_tier_startup.rs](forest_tier_startup.rs) acquires prepared tiers and
  publishes their readiness. [forest_discovery.rs](forest_discovery.rs) enumerates
  bounded preparation candidates from the current placement index.
  [forest_spatial.rs](forest_spatial.rs) resolves complete coverage cuts.
  [forest_view.rs](forest_view.rs) selects cuts per consumer and connects them
  to placement streaming and rendering.

## Interaction and rendering

- [portal.rs](portal.rs) applies free-flight input, computes endpoint visibility,
  and gates transfer into a prepared destination room.
  The single secondary view prefers demanded, visible portals by ascending
  priority and PortalKey. A pending crossing gives its aperture precedence
  until the destination is ready. [aperture.wesl](aperture.wesl) samples the
  portal camera.
- [editor.rs](editor.rs) owns the interactive authoring session and shares
  resident placement and terrain paths with runtime. [Editor](editor/README.md)
- [environment.rs](environment.rs) turns authored sun, local light, and water
  records into room render state. [Environment tests](environment/README.md)
- [render.rs](render.rs) wires cameras and render passes. [Rendering](render/README.md)
  describes static model residency and G-buffer submission. [rtgi/mod.rs](rtgi/mod.rs)
  coordinates irradiance and ray source readiness. [dlaa.rs](dlaa.rs) sets up
  NGX DLAA and records its applied resolution.

## Diagnostics

- [route.rs](route.rs) drives repeatable movement and editor checks.
  [Scripted routes](route/README.md)
- [spawn_capture.rs](spawn_capture.rs) saves the authored spawn after requested
  readiness gates. [Capture fixture](spawn_capture/README.md)
- [startup_coverage.rs](startup_coverage.rs) correlates startup readiness with
  prepared draw and material evidence. [Startup evidence](startup_coverage/README.md)
- [local_shadow_motion.rs](local_shadow_motion.rs) drives moving local-light
  validation. [Render evidence](local_shadow_motion/README.md)
