# Editor viewport picking

Alt-click selects the authored placement that owns the opaque or alpha-tested
surface at the clicked main-view pixel. An empty pixel, terrain or a merged
forest surface leaves the current selection in place. The portal image is
an aperture in the current room. Cross it to pick in the destination room.
Alpha-blended surfaces leave the opaque selection underneath available.

Two placements can overlap in projection while only one has a triangle at
the cursor. A depth sample and the nearest bounding box cannot identify that
triangle's owner, especially across a masked canopy or a substituted LOD.
The Editor main eye keeps an integer attachment in its existing prepass.
Changing this attachment for each click would invalidate the view's mesh
pipeline specializations and requeue the visible meshes on each transition.
Only a click dispatches a pixel readback.

Direct meshes, packed static batches and per-tree forest packets write their
authored scene ordinal plus one after the active mesh LOD and material mask
take effect. Packet members resolve by source placement ID when their model
rows are prepared. Zero is reserved for surfaces with no individual authoring
identity, including reconstructed HLOD. The Game uses the ordinary prepass.
The attachment requires single-sample rendering and room in the device's MRT
attachment count and byte budget. An unavailable attachment or a scene ordinal
that cannot fit the 32-bit tag leaves the selection unchanged. The placement
list can still address those records.

The [viewport picker](../viewport_pick.rs) requests one physical pixel on
release. The [render readback](../../render/viewport_depth/README.md) returns
the tag only when the submitted main and source depths agree at a positive
depth. A coplanar hit inside the portal rectangle belongs to the aperture.
A superseding gesture or a changed camera, viewport, portal, room
generation, page publication or main-view forest cut invalidates a pending
result. The Editor resolves an accepted ordinal in that room's current scene
and retains the placement ID for editing and Undo.

[Gesture tests](tests.rs) cover input ownership and invalidation.
