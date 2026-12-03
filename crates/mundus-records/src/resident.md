# Resident Records

The accepted store owns an immutable snapshot. The descriptor registry owns schema,
field and enum names, accepted imports, types, and optional defaults. The snapshot
owns package symbols, the winner index and provenance, and keeps shared references
to the accepted descriptors in numeric slot order. Its resident arena borrows
the meaning of each cell from those descriptors. All ordinary winning
definitions are ready to read when the store is returned. The arena outlives
room and placement-page admission. Retaining a clone of the old store retains
its complete generation through a newer publication.

## Physical representation

The resident index searches a sorted array of 8-byte packed keys. The matching
position addresses a root and a cached content fingerprint in separate arrays.
A view borrows its root, whose schema slot and spans identify the record's
fields and inline components. An arena holds contiguous slabs for all roots
in one generation:

| Slab | Address and payload |
|---|---|
| Fields | Parallel arrays of u16 descriptor slots and 8-byte cells. Each struct span contains the fields that were written, in ascending descriptor order. Stable field IDs are resolved through the descriptor. |
| List items | One contiguous span of 8-byte cells per list. The accepted item descriptor interprets all of its cells. |
| Inline components | A schema slot and a field span per component. Components can be traversed independently of the root fields. |
| Authored text | One pooled UTF-8 byte stream and one host-width end offset per distinct value. The preceding end offset or zero starts each value. Equal text shares a slot for this generation. |

A value cell is two u32 words. The descriptor tells the reader whether those
words contain a scalar, a text slot, an enum ordinal, a reference, or the start
and count of another span. Structs and lists nest by span without a heap
container per instance. Field, list and component spans use checked u32
element offsets. Text cells still address table slots by u32. The text table
uses `usize` byte offsets, so on a 64-bit host its stream can exceed 4 GiB
while each offset takes 8 bytes. The builder discards construction indexes
when it publishes. Field and enum names live in the registry's own symbol
pool. The authored text table contains only values of type `text`. Text
deduplication compares contents after a hash lookup and lasts only as long
as the accepted arena.

For a typed reference, the words hold a snapshot package slot and a nonzero
u32 local ID. MREC file slots are remapped when the store is built. The stable
`RecordKey` consists of a package identity and a local ID. Recovering a key from
a view clones the package's existing shared identity. Formatting that key for
display or export is a separate operation. Packed keys are local to the
snapshot; the typed reference view carries the originating generation and the
target schema. The separate `RecordHandle<T>` binds a stable typed link to a
specific snapshot so it can resolve only there.

## Borrowed access

`RecordStore::view` borrows the winning body by a stable key. The view can
expose struct, component, list and reference views without allocating. The
backing store owns the borrowed strings. A field handle binds a name once
and can then address that field in any struct or component of the same
descriptor shape and generation. A handle holds a weak generation association
and fits in independent application state. An outstanding handle does not keep
the slabs or their descriptors alive after the last store drops them.
Full structures use the descriptor slot as a direct cell offset. Sparse
structures search the sorted slots in their own span.

```rust
use mundus_records::{RecordKey, resident::FieldHandle, storage::RecordStore};

fn visual_base_name<'a>(
    store: &'a RecordStore,
    weapon: &RecordKey,
    visual_base: &FieldHandle,
) -> Option<&'a str> {
    let fields = store.view(weapon)?.fields();
    let value = fields.field(visual_base).ok()??;
    let target = store.view_reference(value.as_reference()?)?;
    target.fields().get("legacyId")?.as_str()
}
```

Prepare `visual_base` once with `record.fields().field_handle("visualBase")`.
Use `record.to_document()` only at the boundary that needs an owned document.

`field_with_default` can supply the descriptor's default for an omitted field.
Authored access and document export preserve the distinction between omission
and an explicitly written default. A checked field handle reports
`DifferentSnapshot` after publication and `DifferentStructure` for another
shape within the same generation. It returns `Ok(None)` for a valid, absent
field. List access offers indexed borrowing and traversal. Each list item
reuses the same descriptor. Component lookup uses a schema name, while
iteration yields the component descriptor and struct view together.

Native consumers check the accepted schema owner and version before using
their descriptor's field IDs and borrowing values to prepare their native
representation. Walking a checked field, list or link and looking up another
accepted definition require no payload read, parse or heap allocation. A DTO
may own data required by its consumer. `to_document` explicitly allocates an
owned tree, field names, authored text and formatted references for the Editor
and export boundaries. The Game store retains the compact cells. Source
authoring and package export remain separate operations.

The MREC wire layout and validation contract have their own
[specification](../../../docs/records-binary.md). `LayoutStats::resident`
reports numeric cell counts and exact slab payload bytes, with distinct text
values and their UTF-8 size. The count excludes roots, the package and
descriptor indexes, provenance, and allocator overhead. The
[cost probe](../../mundus-game/examples/record_cost.rs) measures retained heap
payload and the temporary peak separately from logical and packed sizes.
