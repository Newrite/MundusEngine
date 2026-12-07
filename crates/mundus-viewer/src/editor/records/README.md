# Records in the Editor

The installed **Records** tab groups the accepted profile by schema, with
geometry subtypes for native base objects. Each stable RecordKey or
PlacementKey appears once. Search matches stable keys, authored Editor IDs
including overridden IDs, and available display names. Package and active-mod
filters use participation in authored history. Removed keys can be shown on
their own. Use Ctrl+F (Command+F on macOS) to focus search. Press Enter or
Down to enter the results. The tree highlights the keyboard row. Up and Down
move between visible rows, Left and Right collapse or open branches, and
Enter toggles a branch or selects the focused record. The package picker
searches within the profile's enabled package IDs.

Fields initially compare the origin, active mod, and profile winner. History
shows each operation in application order. Check providers there to pin
columns and select a provider to inspect its operation and provenance. Choose
**All versions** for a horizontally scrollable comparison or **Suggested**
to restore the initial columns. The field column and version headers stay
visible during scrolling. Drag a header's right edge to resize its column.
Double-click the edge to restore automatic width. The Source and Winner roles
follow the authored history. Editable identifies a writable Put, and Editing
names the package that receives the current field draft. **Differences only** compares the shown authored
Put values, including component and field presence. Fields distinguish
**No operation**, **Remove**, **Omitted** with its schema default when
applicable, and **Authored default** for an authored value equal to that default. For
Image and Model records, **Profile asset file** shows the resolved payload's provider
and path. An asset-only mod can supply the payload while another package
provides the winning definition.

Field previews show compact numbers, including units declared in names such
as massGrams. Material tint has an sRGB swatch and RGB components. Use the
arrow alongside a reference to open its target. The aggregate disclosure
opens its members, and **Inspect value** or the cell's context menu exposes
the exact value for clipboard copy. Clipboard copy uses the value from that
version before preview formatting. **Copy field** transfers authored presence
to another package through the draft workflow.

Click a field in a writable Put to edit the version's own package. The
comparison names the edit destination. **Apply draft** validates the edit
and updates the comparison. **Active mod editor**
opens the existing inspector and KDL tools. It edits the active mod's Put
or offers **Apply first override** when that mod has no operation. Both views
share drafts keyed by record and destination package. Switching Records rows,
versions, or workbench tabs keeps unapplied drafts. **Version actions** keeps
the selected version's commands accessible in a compact pane.

Select a cell and use **Copy field** to transfer its authored value or
absence. An existing destination Put supplies the other fields and
components. For a first override choose a full starting version explicitly.
**Copy as override** retains the record key. **Copy as new record** assigns
the next key of the destination package. **Create patch** starts a named
package with a full override from the selected version. The copy dialogs show
the source, destination and key behavior. A copy can use a source version
with draft changes. Apply unapplied input in an existing destination before
copying over that operation. The destination keeps its declared dependencies and
adds those needed by its operations. A new copy destination joins the Editor
comparison after its initial draft passes preview validation. If validation
fails, correct the source and retry with the same package name. Publish the
draft from **Changes** and enable the package for Game through the profile
browser.

The Records catalogue builds once per accepted store using resolved headers
and borrowed display fields. Search and filter changes refresh its visible
rows. Definition selection loads only that key's authored versions
asynchronously. The tree and history lay out visible rows. Comparison borrows
values from the selected versions and formats visible cells. Game keeps the
resident effective values and releases the source layers after admission.

**Apply preview** validates the complete edited operation against its
descriptor and checks its references against the accepted graph, even when a
later package hides it. Unchanged optional fields, components, and neighboring
operations retain their authored presence. An accepted Material change
replaces affected room bindings through ordinary render readiness. A weapon
edit updates the Records snapshot without preparing geometry or surfaces.

**Changes** shows the fields and operations each package would publish, the
MREC path, and the last save result. It separately shows typed field input
that still needs Apply. Review and select the packages to publish. The control
blocks packages with unapplied input until you apply the field draft.
Each selected MREC is written atomically to the path in its manifest, and
other drafts remain open. The writer checks accepted file receipts and
validates each candidate in the saved Game profile. A dependency on another
package's new key requires its published definition. A failed package stays
selected for retry. The installed writer checks terrain section receipts
without resolving placements or rematerializing terrain for a Records edit.
**Save records** uses the direct authoring layer for a detached world.
Saving keeps value-edit history and closes history across a local key
allocation now reserved by the published ledger.

## Records window

Drag the **Records tree** header to move it to either side. Its dotted divider
resizes it in both the main and detached windows. Use **Layout** to show the
tree again or restore its default position and width.

Choose **Detach to window** in Records and move the native window by its title
bar. The main window returns to World. Its **Records** tab focuses the detached
window. **Reattach** or the native close button returns the workspace to the
main window with its current selection, comparison, and unapplied drafts.
The editor remembers the detached position during the session and centers it on
the primary monitor when the saved position is inaccessible.

Use Ctrl+Z (Command+Z on macOS) for Records Undo, and Ctrl+Shift+Z or Ctrl+Y for
Redo. A focused text field uses its own editing history. Version dialogs open
with Records. **Review & save packages** opens Changes in the main window.

`python -B tools/verify_editor_records_window.py <new-output> --binaries <release-bin-directory>`
reproduces the installed Portal Lab checks with offscreen rendering. On a
separate test desktop, run the installed Editor with
`Game.exe --editor-browse --profile Default` and check detach, native movement,
reattach, and close against the operating system's window and monitor data.

## Placement history

Placements use their own key and package history. Each Put shows its own
World and Space, base object and authored placement fields. A historical
Remove shows the preceding Put's last location as provenance. The base object
link opens a definition in Records. This navigation uses the accepted placement
history and leaves the World selection and admitted rooms alone.

The World inspector can open the same history through **Compare**. It supports
left-click and Alt-click selection, PlacementKey search, **Browse placements**,
and **Affected by
active mod**. The selected World locator supplies the effective World selection.
**Inspect material** follows a visible placement's base surface in Records.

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
