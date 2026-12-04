# Records

Records resolves ordinary definitions for one accepted content profile. Game reads packed descriptors and values at profile open. An Editor or tool can also use KDL for authoring and exchange. Each renderer or gameplay module owns the projection from a validated value to the structures it consumes. [Source map](src/README.md) · [MREC specification](../../docs/records-binary.md) · [Portable installation](../../docs/records-installation.md)

## Identity and resolution

| Address | Owner and lifetime | Purpose |
| --- | --- | --- |
| `PackageId` + `LocalId` | Origin manifest and persistent issuance ledger | Published identity across rename, package relocation, repack, edits and winner changes. |
| Typed record reference | Stored content | Targets that key and requires the declared record type. On disk it uses a package-table slot and a nonzero u32. |
| Qualified schema ID, owner, version and descriptor fingerprint | Exporting package and its imports | Pins the meaning of stable field tags. Load order cannot replace another package's type. |
| Optional EditorID | Declaring operation | A human-readable label. Multiple records may have the same label. |
| Interned symbol or packed key | One table | Compares names or locates a row inside that table. Persist the qualified name/key when crossing tables. |
| Runtime handle | One accepted snapshot | A typed binding checks its generation on use. A reader retaining the old snapshot continues to observe that generation. |
| Fingerprint | Versioned recipe, descriptor or effective input | Establishes validity for a specific product; a record can change its fingerprint throughout its life. |
| Material handle | Native resource owner | Multiple independent record identities can bind the same immutable preparation. [Material preparation](../../docs/records-materials.md) |

A package ID has lowercase dot-separated segments beginning with an ASCII letter. Hyphen-separated subparts contain lowercase letters or digits. `mundus.base:0x10` addresses local number 16. The stable address is fully specified by `PackageId` and a nonzero `u32` `LocalId`, without a UUID. The issuance ledger covers every record type of its origin. Removal by an overlay writes a tombstone. Retiring an origin number permanently reserves it. After issuing 0xffffffff the ledger reports exhaustion. Old values outside the range fail migration before publication.

A profile pins packages. Exact release requirements and explicit before/after constraints precede profile-position tie breaking. A cycle in these ordering constraints, missing dependency, duplicate package, descriptor conflict or bad import rejects the profile. A package that refers to or overrides a foreign origin declares it directly. The resolver first determines whole-record winners, then checks the references of the effective graph. Compatible cycles between records are valid.

Each package can contribute one operation per key. A `Put` owns the entire value, including its inline components. Missing optionals follow their descriptor's presence/default semantics. A winning `Remove` yields a tombstone. A later valid `Put` revives the key with its published type. A present typed link must target a live value of the expected type; an optional reference may be omitted. Inspection exposes provider order, source and the resulting winner.

## Ownership and memory

A published store retains compact definitions, descriptors, names, provenance and a lookup index through room unloading. Reads borrow the pinned winner. Runtime drops losing bodies after resolution. The authoring view can retain layers for inspection and reconstruction. A candidate profile is validated before its reader becomes visible. Saved instance state and authored spatial identities have separate owners. The WorldIndex v10 binding table attaches world-local base IDs to ObjectDefinition keys. Placements stay with the spatial store. [Native catalogue](../../docs/records-materials.md)

Each winning definition has a root in the generation's value arena. Fields and components use numeric descriptor slots. Structs and lists use spans in shared arrays. A reference holds a snapshot package slot and its origin's local number. Authored text shares a generation-owned UTF-8 pool. Field names, enum spellings and defaults belong to descriptors. Consumers borrow these values through `RecordView`. A prepared field handle checks its generation and containing structure. Editor materializes values when opening a draft. [Resident layout and API](src/resident.md)

The [cost probe](../mundus-game/examples/record_cost.rs) measures opening, retained and peak heap allocations, shuffled-key reads, typed weapon projections and explicit owned documents on the same packages. The [workload generator](../../tools/bench/records_workload.py) writes a KDL benchmark package with synthetic weapons linked to the installed Portal Lab visual definition.

The native surface table projects definitions at startup and on edits. Mesh, image and GPU backing follow their own demand, readiness and retirement policies. Texture references alone do not request residency. The placement authority continues to own spatial pages and identifier lookup. Definitions can reference one another for shared physics shapes, animation parameters, environment and prefab parts. Inline components belong to their containing record. A physics or animation consumer can likewise share *prepared* values after equality checks include its runtime recipe and resolved dependency versions. The consumer keeps control of readiness and safe replacement.

A future rule evaluator can consume the resolved graph and emit versioned explicit transformations with provenance before native preparation. HLOD and other derived data depend on effective inputs and recipe versions. Their owners may schedule background regeneration with generation checks and safe retirement. Instance persistence, gameplay behavior and rule execution have distinct owners.
