# Records in the Editor

Open a definition by stable key, Editor ID, or the mounted catalogue in
**Records**. Editor IDs can match more than one key. After Alt-click selects a
placed object, **Inspect selected placement material** follows its base's LOD0
binding.

The inspector edits the active mod's own operation when it has one. If it has
no operation, the inspector identifies the effective source and offers
**Apply first override** after a field changes. **Compare** opens the selected
record in a wide table below the viewport. It lists contributing packages in
resolved load order and includes an empty active-mod column when applicable.
Click a field in a writable Put to edit that package's value. **Apply draft**
validates it and updates the comparison. The table and inspector share the
draft for the same package and record. The inspector and world tools keep
writing to the active mod. Switching records retains unapplied field edits.
The active mod picker can carry Records drafts and history through a target
change. **Differences only** compares authored Put values, including field
and component presence. Remove has no body.

Select a cell and use **Copy field** to transfer its authored value or
absence. An existing destination Put supplies the other fields and
components. For a first override choose a full starting version explicitly.
**Copy as override** retains the record key. **Copy as new record** assigns
the next key of the destination package. Both show the source and allow
creating a named mod. A copy can use a version with draft changes. The
destination keeps its declared dependencies and adds those needed by its
operations. Creating a mod adds it to the Editor comparison. Enabling it in
Game requires a separate profile edit.

The Records workspace reads version bodies for the selected key from the
accepted editing snapshot. Each asynchronous selection owns its result, and
changing selection or publishing a preview replaces it. The table opens in
browse sessions without an active mod. Game keeps the resident effective
values and releases the source layers after admission.

**Apply preview** validates the complete edited operation against its
descriptor and checks its references against the accepted graph, even when a
later package hides it. Unchanged optional fields, components, and neighboring
operations retain their authored presence. An accepted Material change
replaces affected room bindings through ordinary render readiness. A weapon
edit updates the Records snapshot without preparing geometry or surfaces.

**Save packages** lists drafts, paths and publication results. Apply pending
field input before saving that package. Select the packages to publish.
Each selected MREC is written atomically to the path in its manifest, and
other drafts remain open. The writer checks accepted file receipts and
validates each candidate in the saved Game profile. A dependency on another
package's new key requires its published definition. A failed package stays
selected for retry. The installed writer checks terrain section receipts
without resolving placements or rematerializing terrain for a Records edit.
**Save records** uses the direct authoring layer for a detached world.
Saving keeps value-edit history and closes history across a local key
allocation now reserved by the published ledger.

## Placement history

In installed `Game.exe --editor-browse`, open **World** and Alt-click a
registered instance, find its PlacementKey, or choose it under **Browse
placements**. The selection identifies its name, key, editable version and
space, and the full profile's winner independently. **Compare** opens Records
and shows each package in session order
with its authored Put fields or Remove. An adopted canonical scene row is
identified separately. A placement whose winning Put targets a different world
can have a history and a Missing result in the current world.

**Affected by active mod** lists keys with a published Put or Remove in that
package, including overwritten or identical operations. Each Put links to its
own base object's Records table. Following a link preserves the active mod and
Records drafts. A visible ID still drives **Inspect material**. Search and
comparison work without a write target or a resident room. This inspector
supports placement viewing.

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
