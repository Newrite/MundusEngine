# Records schemas

Mundus schema source uses [KDL 2.0.0](https://kdl.dev/spec/), parsed in v2 mode.
The Mundus contract adds typed declarations and rejects duplicate properties,
unknown entries and type annotations. Source KDL can retain its original
formatting and comments. Packed descriptors preserve schema meaning and
generate canonical KDL without those source details.

| Form | Meaning |
| --- | --- |
| `record "schema.id" 1 extensions=#true { ... }` | Record type, written with a nonzero schema version. The owning package comes from the manifest. Extensions default to false. |
| `component "schema.component" 1 { ... }` | Component type and version, independent of any instance. |
| `field 1 "name" "kind" optional=#true default=...` | Nonzero u16 field ID local to the containing structure. Required by default. A default is available only for optional scalar fields. |
| `component "schema.component" required=#true` | Child of a record declaration. Admits the named component, requiring it when true. |
| `applies-to "schema.id"` | Child of a component declaration. An empty set permits any admitting record type. |
| `import "schema.id" owner="package" version=1 fingerprint="..."` | Imports the exact declaration of the specified owner, version and 32-byte hexadecimal fingerprint. |

Field kinds are `bool`, `text`, `u16`, `u32`, `f32`, `enum`, `ref`,
`struct` and `list`. Numbers accept inclusive `min` and `max`. Their defaults
are the representable range of the corresponding type, restricted to finite
values for f32. An enum has unique `case "name"` children. A reference sets
`target="record.schema"`. A struct contains field declarations. Lists use
`min` and `max` for element counts and one `item "kind"` child whose remaining
properties and children follow the corresponding kind. The minimum length
defaults to zero and the maximum to 2³²−1.

Presence survives a round trip independently of a field's default. An omitted
optional field has no encoded value. Readers that want a fallback can use the
declared default. Explicit values are kept even when equal to the default.
Null is outside this schema model.

A record can contain one inline value per admitted component type. A foreign
package can supply a component for an open record, subject to declared
applicability and explicit visibility of its descriptor. An inline component
is part of the full record override. A component field can link to a
separate overridable record. This models, for example, an inline animation
binding with a reference to a reusable animation set, a physics body
component with a reference to a surface definition, or a prefab composition
component holding a list of typed child definitions. Consumer modules
interpret those values and control instance creation and behavior.

The published registry retains one owned descriptor per qualified schema name.
Imports identify existing descriptors and preserve ownership. The fingerprint is
BLAKE3 with derive-key context `mundus.records.schema.v2`, over the UTF-8 owner,
a NUL separator, and canonical KDL for the single descriptor. Canonical export
sorts fields by ID, enum cases by name, and component declarations by schema ID.
Ranges and defaults of f32 are canonical binary32 values; negative zero is
canonicalized to positive zero in descriptors. Source package paths and
schema comments do not enter the fingerprint.
