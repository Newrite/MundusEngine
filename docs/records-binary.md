# MREC package format version 1

Each `.mrec` holds one package and any number of record operations. The companion package and profile manifests locate the archives and select asset mounts. The package ID comes from the embedded package table and must agree with the manifest. The filename and its directory can change without altering a key.

All integers and IEEE 754 binary32 values are little-endian. Widths below are in bytes. Struct layout, padding, and memory addresses from an implementation are irrelevant. A Boolean occupies one byte with value 0 or 1. Collection counts occupy four bytes and exclude `0xffffffff`. Counts are bounded by the bytes remaining in the enclosing section or value. Text is UTF-8. File offsets and lengths are unsigned 64-bit quantities even though identifiers and table indices use 32 bits.

## Header and directory

| Offset | Width | Value |
|---:|---:|---|
| 0 | 8 | `4d 55 4e 44 52 45 43 00` (ASCII `MUNDREC` and zero) |
| 8 | 4 | Format version, currently 1 |
| 12 | 4 | Section count, currently 5 |
| 16 | 32 | Raw unkeyed BLAKE3 digest of bytes from offset 48 through EOF |

Five 24-byte directory entries follow at offset 48. Each consists of kind `u32`, reserved zero `u32`, absolute file offset `u64`, and length `u64`. The entries and sections are ordered by kind. The first section starts immediately after the directory at byte 168. Later sections start at the next multiple of eight after the end of the preceding section, with zero padding if necessary. There is no trailing padding. Items inside a section are tightly packed.

| Kind | Section |
|---:|---|
| 1 | Strings |
| 2 | Package table and ledger |
| 3 | Descriptor and import table |
| 4 | Record index |
| 5 | Record values |

Readers reject unknown format versions, invalid UTF-8 and indices, unsupported tags, incompatible schema imports, out-of-range data, reserved bits, overlapping or out-of-file ranges, truncation, and digest mismatch. Check addition and host-address conversions before slicing. No decoded records become visible to the application until the package set, its resolution, and references are validated. The digest checks accidental corruption. A publisher that can alter the file can generate a different digest. Filesystem staging and publication belong to the authoring tool. Assets continue to use VFS integrity and publication.

## Strings and package slots

The strings section has a count followed by that many `(byte length u32, UTF-8 bytes)` entries. Strings appear once per archive and their sequence assigns zero-based slots. A string slot consumes four bytes. String contents are interned for descriptor construction. Their file slots have meaning only within the package.

The package section stores the following in sequence.

1. A count and that many package ID string slots in ascending package ID order.
2. The package's own package slot and its nonzero release, both `u32`.
3. A count and that many `(dependency package slot u32, required release u32)` pairs in ascending slot order.
4. A count and that many package slots for each of the `before` and `after` constraints, in that order.
5. Ledger high-water LocalId `u32`, an exhausted Boolean, a count, and retired LocalIds `u32` in ascending order.

A record key uses `(package slot u32, nonzero LocalId u32)` wherever it occurs. The package table maps the slot back to its stable identifier. Active load order, file path, and a record's current winner have no effect on that key.

## Compiled descriptors

The descriptor section has a count and then entries in ascending schema-ID order. This sequence assigns zero-based schema slots. An entry begins with the schema ID string slot `u32`, owner package slot `u32`, version `u32`, and tag `u8`. A package defines its own descriptors and lists the signatures of imports. The accepted packed dependency supplies each imported descriptor.

| Tag | Payload |
|---:|---|
| 0, record | Boolean allowing additional inline component types, a count and `(component schema ID string slot u32, required bool)` pairs in ascending ID order, then field descriptors |
| 1, component | Count and applicable record schema ID string slots in ascending ID order, then field descriptors |
| 2, import | 32-byte schema fingerprint |

The import pins namespaced ID, owner, version and fingerprint. The owner must be an explicit package dependency. The fingerprint is BLAKE3 with derive-key context `mundus.records.schema.v2`, over the UTF-8 owner ID, a zero byte, and canonical semantic KDL for the single schema. The packed reader obtains schema structure from the binary descriptor. It needs no KDL file. The tooling's schema formatter defines the fingerprint's canonical text form.

A field block is a count and field descriptors in ascending order of nonzero stable ID. A field descriptor has a stable ID `u16`, name string slot `u32`, optional Boolean, kind descriptor, has-default Boolean, and the default value when present. Optional scalar defaults use the kind's ordinary binary value encoding. An absent value remains absent on disk.

| Kind tag (`u8`) | Descriptor payload | Value payload |
|---:|---|---|
| 0, Boolean | None | Boolean |
| 1, Text | None | String slot `u32` |
| 2, unsigned 16-bit | Inclusive minimum and maximum `u16` | `u16` |
| 3, unsigned 32-bit | Inclusive minimum and maximum `u32` | `u32` |
| 4, finite float | Inclusive minimum and maximum binary32 | binary32 |
| 5, enum | Count and case string slots in ascending lexical order | Zero-based case ordinal `u32` |
| 6, record reference | Target record schema ID string slot `u32` | Record key, two `u32` |
| 7, structure | Field descriptor block as above | Object block as below |
| 8, list | Inclusive minimum and maximum count `u32`, then one recursive item kind descriptor | Count followed by item values |

Kind and value readers limit recursive calls to depth 64. Entering a field's kind or value, a structure's field block, or a list's item adds one level. A top-level field block starts at depth zero. For descriptor links, the target schema is supplied by the owning package or an exact import.

## Index, keys, and values

The index begins with a count. Each 40-byte row contains these members in order.

| Width | Member |
|---:|---|
| 8 | Record key |
| 4 | Schema slot |
| 4 | Optional EditorID string slot, `0xffffffff` if absent |
| 4 | Operation, 0 for Put and 1 for Remove |
| 4 | Reserved zero |
| 8 | Body offset relative to the start of section 5 |
| 8 | Body byte length |

Rows are ordered by ascending package ID and then numeric LocalId, with one operation per key in a package. Their ranges cover section 5 contiguously in index order. An origin row must be a Put for a live issued key. Remove is an overlay operation that stores no body and still specifies the key and type. Put stores an object block followed by a component count and component entries ordered by ascending schema slot. Each component entry is a component schema slot `u32` and one object block.

An object block stores a count of explicitly present fields, then entries in ascending order of stable field ID. Each entry is field ID `u16` followed immediately by the value for its compiled kind. Optional fields omitted from the block can be read with their declared defaults through the schema. Encoding the default explicitly keeps the field present. Empty inline component maps and absence of inline components both encode as component count zero. Full Put independently supplies the entire object and component list.

Schema-driven values reuse the string, package, and descriptor tables and avoid repeated names, per-value kind tags and per-field lengths. Readers must understand the exact descriptors and format version before traversing a body. This leaves unknown type data inspectable through embedded descriptors while keeping targeting and decoding off the frame path. Packing rounds binary32 values to the declared precision and writes zero with positive sign. Readers reject negative zero and nonfinite binary32 representations.

The independent [Python fixture reader](../tools/read_mrec.py) interprets the directory, package slots, descriptors, and values from this specification. It uses standard Python and skips digest and resolver checks. Runtime and authoring use the Rust reader.

The admitted profile remaps file-local slots into a compact snapshot with numeric fields and references. The wire encoding and the snapshot layout have separate contracts. [Resident layout and borrowed API](../crates/mundus-records/src/resident.md)
