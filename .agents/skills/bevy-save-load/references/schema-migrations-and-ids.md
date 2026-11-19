# Current schema versions and stable identity

This reference is adapted for a project that does not retain backward compatibility
for its own protocols or schemas. The filename is retained for upstream link stability;
it does not require runtime migrations.

## Keep three version concepts separate

- **Envelope/format version:** byte framing, codec, compression, checksum layout.
- **Schema version:** shape and semantics of the saved records or DTO.
- **Content build/version:** catalog data required to interpret content IDs.

A new codec need not change quest semantics. A balance patch need not change byte
framing. Record these identities so a consumer can check the exact current contract.

## Current version only

Validate the declared envelope and schema versions before decoding the payload.
Accept only versions implemented by the current build. An unsupported old or future
version produces a structured error; do not guess from bytes or fall back to an old
reader. Do not retain historical DTOs, migration chains, compatibility aliases, or
legacy protocol handlers.

When an owned format changes, update its writers, readers, fixtures, documentation,
and generated artifacts together, then remove the old implementation. Rebuild cooked
content and caches from authoritative records when possible. Do not silently delete
or overwrite user-authored source data or unsupported save files.

After deserializing the current DTO, validate domain invariants:

- unique stable IDs and resolvable required references;
- finite positions/numbers and legal ranges;
- bounded collection sizes and decompressed bytes;
- valid graph ownership and required cycle constraints;
- known content IDs or a deliberately modeled current-schema unknown-content value.

## Stable ID choices

Use namespaced strings (`base:block/stone`), UUIDs, or another domain key whose
identity is explicit. Display names and translations can change. Dense numeric
indices are useful runtime values after resolving records for the current process.

Serialize `SaveId`, not Bevy `Entity`, for persistent relationships. Allocate objects
first, build an ID map, then resolve references. Reject missing required targets before
committing the staged world; define what missing optional targets mean.

Reference assets by stable VFS paths plus labels or product-owned content IDs, not
transient `AssetId` or handle internals. Voxel data can store stable block IDs directly
or through a save-local palette whose entries are stable IDs.

## Current-format fixture matrix

Cover:

- current empty/minimum and representative nontrivial records;
- current valid Unicode and optional data;
- corrupt checksum, bad magic, truncated payload, and decompression limits;
- duplicate IDs, dangling required references, invalid floats and ranges;
- rejection of unsupported envelope/schema versions.

Round-trip the current format, and also compare against independently specified
expected values: an encoder and decoder can share a bug. On an owned schema bump,
replace obsolete valid fixtures and delete their old decoding code; retain a small
invalid-version rejection case without implementing its historical payload schema.
