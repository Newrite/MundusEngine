# Records in the Editor

The **Records** panel opens a definition by its stable key or from the mounted
catalogue. After Alt-click selects a placed object, **Inspect selected placement
material** follows its base's LOD0 binding. The panel shows the origin in the
key, the winning provider, and the contributing records in load order. Typed
links can open the target in the same inspector. Descriptor fields drive the UI
for both native and game definitions.
An unavailable schema is listed with its source and version. The Editor can
save independent overrides while preserving the original opaque source bytes.

**Apply preview** validates a complete replacement in the same resolver used
by Game and cook. Record reads, dependency resolution, and native surface
preparation use the I/O pool. A rejected candidate keeps the prior snapshot.
Undo and Redo resolve the previous or next complete record. An accepted
Material change replaces the affected room bindings through ordinary render
readiness. Weapon-only edits update the records view without preparing those
bindings.

**Save records** compares the current profile and writable predecessor under
the save transaction and publishes the sparse record package at
`<editor-directory>/records/package.json`. The placement, portal and terrain
controls continue to save the world user layer with **Save edits**. Each authoring
operation targets one of these stores. Reopening the same profile and editor
directory restores the saved record overrides.

## Scripted native verification

Run the ordinary viewer in Editor mode with its records profile and
`--records-editor-proof <directory>`. Supply a new directory containing
`recipe.json`:

```json
{
  "space": "courtyard",
  "placement": "sculpture-west",
  "material": "mundus.base:0x1",
  "edits": [
    {
      "key": "mundus.base:0x1",
      "field": "color",
      "before": [0.8, 0.6, 0.4],
      "value": [0.2, 0.7, 0.9]
    },
    {
      "key": "mundus.base:0x2",
      "field": "damage",
      "before": 10,
      "value": 20
    }
  ],
  "observe_bases": ["sculpture", "obelisk", "courtyard-portal-wall-west"]
}
```

The keys and values must match the effective fixture chosen for the run. The
route uses the ordinary Editor selection and transaction handlers. It records
providers, field values, effective native surfaces and primary-window captures
during preview, Undo and Redo, then saves the result. Add `"reopen": true` to the
recipe in another fresh proof directory to verify the saved values on a second
launch. Use the same editor directory for the two launches. Native captures are
taken after the room's normal render-readiness gate.
