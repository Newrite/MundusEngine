# Records in the Editor

Opening a record borrows its compact field and component views. The selected fields acquire owned editable values for the draft, including unknown game and mod components. Link navigation uses the accepted snapshot's numeric targets and their persistent keys.

The **Records** panel opens a definition by its stable key or from the mounted
catalogue. After Alt-click selects a placed object, **Inspect selected placement
material** follows its base's LOD0 binding. The panel shows the origin in the
key, the winning provider, and the contributing records in load order. Typed
links can open the target in the same inspector. Descriptor fields drive the UI
for native and game definitions and for mounted data-only types. **Inline
components** shows their field values using the same schema metadata.
**Resolved links** follows typed links in fields, nested values, lists, and
components. Invalid or missing descriptors prevent profile publication.

**Apply preview** validates a complete replacement in the same resolver used
by Game and cook. Inspecting an ordinary definition reads the accepted
resident snapshot. Candidate resolution, validation and native surface
preparation use the I/O pool. A rejected candidate keeps the prior snapshot.
Undo and Redo resolve the previous or next complete record. An accepted
Material change replaces the affected room bindings through ordinary render
readiness. Weapon-only edits update the records view without preparing those
bindings. Editing a normal field preserves the complete set of inline
components, including those defined by other packages.

**Save records** compares the current profile and writable predecessor under
the save transaction and atomically publishes the writable package's
`Records.mrec`. Save keeps value-edit history and closes history across a
local key allocation that the published ledger now reserves.
Reopening the same profile and writable package directory restores the saved
records without an authoring project. Placement, portal and terrain still use
the world user layer and its **Save edits** operation.

## KDL import and export

Open **KDL import and export** and export a selected record to get a complete
operation. Paste or change a single operation, then use **Apply KDL preview**.
Choose a mounted record type and use **New draft** to generate a `Put` with
the writable package's next key. Fill required references and list items
before applying. Committing follows the same validation, Undo/Redo and save
path as structured field editing. Removing an optional component from the
exported operation removes its value in the accepted preview.

See the [authoring grammar](../../../../../docs/records-authoring.md) for
complete-package exchange and examples.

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

An edit's `field` accepts a JSON pointer for nested values and components, such
as `/$components/example.extension.gate/threshold`. The optional `absent` list
contains `{"key": "...", "pointer": "..."}` checks for the accepted snapshot
before edits or on reopen.
