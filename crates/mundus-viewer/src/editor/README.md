# Viewer editor

[editor.rs](../editor.rs) coordinates the authoring session, egui panels, edit
commands, and the separate writable user layer. [World editor model](../../../mundus-world/src/README.md)

The installed Editor [workbench](workbench.rs) has separate World, Terrain,
Records, and Changes workspaces. Drag the World inspector, Terrain tools, or
Records tree by its header to the **Dock left** or **Dock right** target. Drag
the dotted divider to resize. **Layout** shows or hides these panels and
restores defaults. The Editor saves these preferences to `Editor/Layout.json`
in the installation. Profiles and packages remain independent of this file.
[Records can detach](records/README.md#records-window) into a native window and
uses the same tree layout in both contexts.

The main camera and picking share the pixel-aligned viewport published before
rendering. The egui pass places panels and diagnostics against the applied
camera rectangle and queues dock changes for the next frame. The main viewport
keeps its camera pose and streaming working set behind Records and Changes.
The World inspector names the version in the scene and the active mod.
**Edit version in …** opens that mod's own placement and space. Selecting
another visible placement moves the inspector and outline while the edited
version stays in the scene. **Select edited placement** resumes work on it.
**Return to profile view** restores the saved room, camera pose, and portal
state. Use **Placement identity and source** for exact keys and **Compare
versions** for package history.

The installed viewport claims each gesture at its native press position. A
short left click selects. Alt + left click also selects and Alt + left drag
orbits. Middle drag orbits about a stable point and F frames the selected
placement's bounds. Right drag looks in place. Shift + middle or right drag
pans. The wheel moves along the cursor ray using a qualified opaque depth
sample or the plane through the orbit point. It scales the eye and orbit
point about that cursor target. Hover over the viewport to fly
with WASD and change world height with Q/E. Shift accelerates, with a higher
speed in large spaces. Text input, popups and the detached Records window
take precedence over flight. The header's **Controls** label shows the
bindings.

The gizmo and the selected Terrain brush reserve their own left gestures.
In Terrain, select **Raise / lower**, **Smooth**, or **Paint**. Click for a dab
or drag over the terrain and release to apply one undoable stroke. The stroke
uses the visible terrain surface. Crossing an object or portal cancels the stroke. **Select**
returns left click to placement inspection. Escape, leaving the viewport and
losing focus cancel an unfinished gesture. Camera movement runs through the
same terrain, streaming and portal checks as Game.

- [hlod.rs](hlod.rs) stages derived products from current effective placement
  pages. [Editor HLOD](hlod/README.md)
- [lighting.rs](lighting.rs) edits the runtime lighting profile. The authored
  sun remains world data saved through the world editor. [Profile validation](lighting/README.md)
- [texture_retention.rs](texture_retention.rs) edits the streaming retention
  profile used by the texture owner.
- [Viewport picking](viewport_pick/README.md) resolves a click to an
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
