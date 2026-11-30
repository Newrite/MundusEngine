# Editor HLOD

[hlod.rs](../hlod.rs) stages derived products and accepts completed work only
for the current effective placement source. It shares product identities,
storage, and runtime admission with the packed world path.
Workers recheck the authored file proof at the private catalogue commit.
A competing publication makes the live request reopen the store and retry.

- [source.rs](source.rs) verifies the cooked baseline and tracks the editor's
  current net pose overrides.
- [forest.rs](forest.rs) identifies affected forest cells, rebuilds products,
  and offers them against the live placement authority.
- [tests.rs](tests.rs) covers coalescing, cancellation, locks, and acceptance
  after moves and undo. [Upper-tier case](tests/README.md)

Standalone C3 canopy selection uses the same verified editor placement
snapshot. Changed roots regenerate through the shared forest preprocessor
when the effective content has a canopy recipe. Current-source checks retire
stale regions before publication and reload the catalogue when regeneration
finishes. Unchanged bodies remain eligible, and Undo can restore a prior
product when its source pages match.

Visual forest demand prepares the selected tier closure through the same
preprocessor. Editor root requests admit the current tier plans and their
shared canonical slabs. The visual product store can reuse a matching
content fingerprint across edits and Undo. The current editor request sequence
controls whether that geometry is eligible to render.

For a native undo/redo check, prewarm a region and a neighboring control
through the ordinary canopy cook against the editor's provenance-bearing
base pack. Set `MUNDUS_CANOPY_EDITOR_FIXTURE` to a JSON file with
`space`, `placement`, `translation` and `control_cell`. The placement
belongs to the edited 1024 m node and the control uses signed 1024 m grid
coordinates. Use a held main C3 view that submits both nodes. The check
logs the source request and physical receipt at baseline, move, undo and
redo.
