# Viewer editor

[editor.rs](../editor.rs) coordinates the authoring session, egui panels, edit
commands, and the separate writable user layer. [World editor model](../../../mundus-world/src/README.md)

The installed Editor [workbench](workbench.rs) keeps the world in its centre
and switches the right inspector among World, Records, Changes, and Terrain.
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
- [Records](records/README.md) edits native and game definitions in the mounted
  records profile. The installed Editor's Placement inspector uses the same
  window and opens Records directly from an authored Put. Its history and
  affected-by-active-mod list read the accepted placement index. The selected
  world's locator supplies the effective result independently of room residency.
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
