# Authoring and world cooking

The [editor](../authoring.rs) owns undo and redo, scene residency, and sparse user-layer application. Portal overrides keep the structural frame and stable portal ID. Direction and illuminance can override an existing sun. Placement poses and the two terrain channels override stable space-local targets. UserLayer v9 stores `terrain_heights` and `terrain_paint` independently. Duplicate targets in one channel, dangling targets and read errors other than an absent optional layer fail validation.

`WorldEditor::open_index` allows scenes to load on demand. Loading and eviction preserve the edit journal, and only the current scene revision can install an asynchronous result. Saving an inherited layer validates pending sparse edits before publishing them.

`WorldEditor::open_installed_terrain` takes the accepted effective field and the
writable package's explicit height and paint values. Height and Smooth author
heights, Paint authors palette slots. Undo restores the previous owned value
or its absence, which reveals the inherited value for that channel. The
installed workspace exports local H/P values to the package writer. A later
package blocks writes to its own channel and sample coordinate. Other
channels and coordinates remain editable, and Save keeps any masked local
overrides.

[cook.rs](cook.rs) transforms one checked scene at a time and emits terrain pages, overview tiles, and placement products. Scenes are checked against `NativeWorld` before cooking or editing. Placement pages carry the geometry dependencies used by startup validation. The cooked WorldIndex v10 retains authored binding IDs, their RecordKeys and provenance. The caller supplies verified cache reuse, stages complete assets with length checks, and controls publication.
