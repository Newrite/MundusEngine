# Editor viewport picking

In the installed Editor, left click selects the authored placement that owns
the opaque or alpha-tested surface at the clicked main-view pixel. A short
Alt + left click also selects. The loose source Editor uses Alt + left click. An empty pixel, terrain or a merged
forest surface leaves the current selection in place. The portal image is
an aperture in the current room. Cross it to pick in the destination room.
Alpha-blended surfaces leave the opaque selection underneath available.

The viewport draws a thin amber silhouette for the current placement. The
published PlacementKey identifies the instance in the profile view. Editing a
specific Put outlines its live preview, including during drag, Undo and Redo.
Room-local selection holds its placement ID and page address. Each frame
resolves those identities against resident draws, so removing or unloading a
placement suppresses its outline even if its old tag is reused.
[Rendering and GPU work](../../render/README.md#selection-outline)

Two placements can overlap in projection while only one has a triangle at
the cursor. A depth sample and the nearest bounding box cannot identify that
triangle's owner, especially across a masked canopy or a substituted LOD.
The Editor main eye keeps an integer attachment in its existing prepass.
Changing this attachment for each click would invalidate the view's mesh
pipeline specializations and requeue the visible meshes on each transition.
A pixel request dispatches one readback.

Direct meshes, static batches and per-tree authoring packets write a placement
tag after the active mesh LOD and material mask take effect. Every material
slot of a model uses the same placement tag. The authoring Editor uses the
scene ordinal plus one. The installed Records Editor tags resident draws in
each room and resolves the tag to the placement ID. Each resident packed page
section gets an independent tag range. Eviction frees the range for reuse, and
the page publication revision prevents stale readbacks from using it. The live
Put preview uses a reserved tag and resolves to its authored key and source
package. The pick context includes the preview draw root and source revision.
Replacing or retiring the draw or switching its authored source invalidates
pending samples.
Zero is reserved for surfaces without an individual placement identity,
including reconstructed HLOD. The Game uses the ordinary prepass. The
attachment requires single-sample rendering and room in the device's MRT
attachment count and byte budget. The placement list remains available when
the picker cannot allocate an attachment or represent the resident rows in
32-bit tags.

The [viewport picker](../viewport_pick.rs) requests one physical pixel on
release. The [render readback](../../render/viewport_depth/README.md) returns
the tag only when the submitted main and source depths agree at a positive
depth. A coplanar hit inside the portal rectangle belongs to the aperture.
A superseding gesture or a changed camera, viewport, portal, room
generation, page publication or main-view forest cut invalidates a pending
result. The authoring Editor retains the accepted placement ID for editing
and Undo. For a registered bulk placement, the installed Records Editor
updates the World inspector using the stable key from the accepted placement
projection. The camera and active tab stay in place. Follow the base record
link explicitly to inspect the definition. A newer search or list selection supersedes pending
pixel results. Selecting a room-local row clears the stable-key history and
keeps the visible ID and room for material inspection.
A move can change that room and its GPU tag while preserving the PlacementKey.
See [Placement history](../records/README.md#placement-history) for the other
ways to select the same instance.

For automation, run Editor with `--headless --capture-spawn <png>` and repeat
`--pick-pixel X,Y` for physical output coordinates measured from the upper-left.
The capture waits for its world and optional fixture to settle before admitting
requests in argument order. The picker shares the placement readback and Editor
selection path with native viewport clicks. If view or scene validity changes during a
readback, the capture waits and samples that request again.

Each `VIEWPORT_PICK_RECEIPT` reports the command ID, GPU request ID, physical
pixel, room, sampled render frame, raw and accepted placement tags, depth, and
outcome. For a registered placement it includes the placement key and the
package that supplied the sampled placement. The capture saves a final PNG after the last result and returns a
failure when the viewport or GPU sample is unavailable. Native clicks require
a focused viewport and a release inside it within the click travel threshold. In the installed Editor,
measure coordinates from the upper-left of the full output, including the
workbench. The picker rejects a pixel on the header or inspector before GPU
submission.

[Gesture tests](tests.rs) cover input ownership and invalidation.
