# Viewer editor

[editor.rs](../editor.rs) coordinates the authoring session, egui panels, edit
commands, and the separate writable user layer. [World editor model](../../../mundus-world/src/README.md)

The installed Editor [workbench](workbench.rs) gives World, Changes, and
Terrain a right inspector. Records uses the main workspace and its own input
while the world view stays admitted at the same camera pose and size.
[Records can detach](records/README.md#records-window) into a native window.
The second egui context renders through a UI-only camera in the existing app.
The main-camera controls and placement picking read input and capture ownership
from the primary window and its context.
`MainViewport` gives the world camera, projection, portal rendering and input
one physical rectangle. A UI-only camera composites across the same final
output and supplies the primary egui context. Switching inspector tools keeps
the viewport geometry and the admitted world and preview. Selecting a Put for
editing explicitly opens its space. Returning to the profile restores the
camera's saved room and pose. Right-drag ownership follows the native pointer
position at the press and consumes the raw motion that follows it. A press
in the toolbar, inspector, or a floating control belongs to the UI.

- [hlod.rs](hlod.rs) stages derived products from current effective placement
  pages. [Editor HLOD](hlod/README.md)
- [lighting.rs](lighting.rs) edits the runtime lighting profile. The authored
  sun remains world data saved through the world editor. [Profile validation](lighting/README.md)
- [texture_retention.rs](texture_retention.rs) edits the streaming retention
  profile used by the texture owner.
- [Viewport picking](viewport_pick/README.md) resolves an Alt-click to an
  authored placement in the current room, including a member of an instanced draw.
- The World viewport's **View** menu shows [frame diagnostics](../render/diagnostics/README.md) in builds with `render-debug`.
- [Records](records/README.md) edits native and game definitions in the mounted
  Records profile. The World inspector can open the same workspace at a
  PlacementKey or base record. Records uses the accepted catalogue and placement
  history directly. World selection uses the keyed placement locator.
  [Placement preview](records/placement_view.rs) binds a transient singleton
  through the room's normal mesh and material owners. Entering and leaving
  the preview changes only the relevant resident page's selected row. Pointer
  samples move the preview draw, and the Placement inspector publishes a
  confirmed draft separately through the active mod's native section.
- [Active mod](mod_target.rs) holds the named disk profile, Editor draft and selected package. Records and Terrain use the same installed publication target.
- [Installed terrain](terrain.rs) edits the profile's accepted terrain field
  with raise/lower, smoothing, paint, undo and redo. Save terrain publishes the
  writable package's height and paint operations. Game and Editor see the same
  accepted result when reopened with that package enabled.
- [tests.rs](tests.rs) exercises widgets, placement identity, saved layers, and
  edit propagation.
