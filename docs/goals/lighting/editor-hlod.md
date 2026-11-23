# File-backed HLOD in the editor

Cook the ordinary, unedited packed baseline from the same loose authoring source used by the editor.

```text
mundus-cook --placement-pages --authoring-provenance AUTHORING_DIR BASE_PACK
```

To build HLOD products while editing, use a separate writable cache and user edit layer.

```text
mundus-viewer --loose AUTHORING_DIR --editor EDITS_DIR --hlod-editor-base BASE_PACK --hlod-cache CACHE_DIR
```

The recipe is `settings/compact-planar-hlod.json`. It defines the target room and groups, product budgets and the `limits.editor_source` grants. Add `--hlod-recipe-root RECIPE_DIR` to read that record from a separate loose VFS first. The cache must lie outside the authoring source, user layer, cooked pack and recipe overlay.

Pose edits and Undo rebuild from the editor's current authored placement journal. The editor shows the progress and result of resolving, building and publishing the current request. Scoped products are published atomically by a worker. An external change to the verified source requires reopening with a current ordinary cooked baseline. Unsupported terrain changes leave the build unavailable until the terrain source is current again.

These products are written to disk. The ordinary renderer continues to draw the editor's live scene.
