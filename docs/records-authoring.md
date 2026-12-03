# Records authoring and exchange

Authors can maintain a KDL 2.0 data source in `Projects/<Project>/`. The cooker
combines it with the package manifest, schema sidecars and compiled
dependencies to publish the authoritative `.mrec`. Game and the installed
Editor accept compiled definitions from the active profile. Tools can export
the complete authoring document from any accepted package without the original
project. See [production layout and commands](records-installation.md).

## Data syntax

One UTF-8 KDL document contains one `package "<id>" version=1 release=<n>
next="<local-id>" { ... }` node. The optional `exhausted=#true` property marks
the end of the ID range. Children include `requires "<package>" <release>`,
`before "<package>"`, `after "<package>"`, `retired "<local-id>"` and record
operations. The compiler checks the manifest and the resulting package
together.

- `put "<key>" "<schema>" version=<n> { ... }` fully replaces one value.
  `editor-id="<label>"` is optional metadata.
- `remove "<key>" "<schema>" version=<n>` records a tombstone.
- `field "<name>" <value>` supplies a quoted string, integer, finite float
  or KDL boolean. The declared field kind identifies typed references and
  enumerations. Reference values use the stable `package:0xlocal` spelling.
- `struct "<name>" { ... }` contains named fields. `list "<name>" { ... }`
  contains ordered `item <value>`, anonymous `struct { ... }`, or anonymous
  `list { ... }` children. Use empty braces for an empty list or structure.
- `component "<schema-id>" { ... }` is a record-level child whose fields are
  checked against the selected component descriptor. One record has at most
  one instance of a component type. Nested type and list rules also apply to
  component fields.

Omit a field to represent absence. An optional field can declare a default
in its schema. The effective value then follows the descriptor while the
authored value remains absent, including on export. Writing the same value
as the default is an explicit presence. KDL uses `#null` for null. A null can
be parsed for diagnostics, and the structural validator rejects it for field
kinds in this slice.

Package export preserves metadata, ledger, keys, versions, operations,
component values, typed link targets, list order and authored field presence.
Comments, whitespace, quoting style and source field order belong to the
original KDL document. Regenerated schema and data sources retain the
semantics recorded in the package.

## Cross-package example

[Mod A](../data/records-extensions/ModA/Schemas/rule.kdl) exports a data-only
record type and two inline component types. Its
[data source](../data/records-extensions/ModA/package.kdl) publishes a shared
record. [Mod B](../data/records-extensions/ModB/package.kdl) instantiates the
imported type, includes both components and refers to Mod A's record.
Compilation records the exact imported descriptor identities and versions
in the packed output. The [overlay](../data/records-extensions/Overlay/package.kdl)
publishes a full `Put` for Mod B's key with one component omitted.

The [explicit import file](../data/records-extensions/ModB/Schemas/imports.kdl) pins Mod A's rule and both component descriptors. For example, the following lines came from inspecting Mod B's compiled package. The package folder can be renamed while the imported schema, component and target record retain these addresses.

```kdl
import "example.extension.gate" owner="example.extension" version=1 fingerprint="a90c9c01660c797219a0ce354bae355cc70bb17d17a8718bd9b0b028f295d107"
```

```kdl
        component "example.extension.gate" {
            field "target" "example.extension:0x1"
            field "threshold" 20
        }
```

Inspecting the Overlay package shows a full Put for the same `example.loadout:0x1`, with threshold 40 and only the gate component. To reproduce the compile, inspect and Editor checks, run the proof with a fresh output directory.

```powershell
python -B tools/verify_records_extensions.py artifacts/records-extensions
```

The proof hashes the executables before provisioning the three packages,
captures package inspection and verification output, detaches all sources and
sidecars, and starts the installed binaries from a different working
directory. It exports the inferred Mod B imports as exact KDL declarations,
compiles with those declarations, and checks that the packed bytes agree.
The independent Python reader verifies the three compiled outputs. The
Editor proof exercises preview, Undo, Redo, save and reopen of a nested
component field with the overlay's omitted component still absent. The
`--prepare-only` option stops after binary publication and inspection.
