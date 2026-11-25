# Authoring and world cooking

The [editor](../authoring.rs) owns undo and redo, scene residency, and sparse user-layer application. Portal overrides keep the structural frame and stable portal ID. Direction and illuminance can override an existing sun. Placement poses and terrain samples override stable space-local targets. Duplicate or dangling targets and read errors other than an absent optional layer fail validation.

`WorldEditor::open_index` allows scenes to load on demand. Loading and eviction preserve the edit journal, and only the current scene revision can install an asynchronous result. Saving an inherited layer validates pending sparse edits before publishing them.

[cook.rs](cook.rs) transforms one checked scene at a time and emits terrain pages, overview tiles, and requested placement products. It shares the editor's user-layer validation. The caller supplies verified cache reuse, stages complete assets with length checks, and controls publication. The index is emitted after its declared products.
