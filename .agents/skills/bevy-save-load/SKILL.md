---
name: bevy-save-load
description: "Use when designing Bevy 0.20 persistence with `DynamicWorldBuilder`, `DynamicWorld::serialize`, `WorldAssetRoot`, `IoTaskPool`, or `SettingsPlugin`: stable IDs, versioned current-schema save DTOs, checksums and atomic writes, snapshots plus sparse deltas, native/browser storage, and safe ECS serialization boundaries."
---

# Bevy 0.20 — save and load

> Apply this guidance only to the current task. Version labels describe the upstream examples; check `Cargo.toml`, `Cargo.lock`, and the resolved dependency documentation/source before using an API. Adapt examples to the project: they do not require a particular architecture, file format, UI stack, or renderer, and do not prohibit forks or redesigns.


## When to use this skill

- Gameplay state needs explicit identity, a current schema, and safe persistence boundaries.
- Large worlds need base snapshots, sparse deltas, compaction, and recovery.
- Native and browser builds need one asynchronous save-service contract.
- Reflected world serialization is being considered as a durable save format.

Serialize an explicit, versioned current data model and convert it to/from the live
ECS. For project-owned protocols and schemas, a version bump replaces the previous
contract: update producers, consumers, assets, fixtures, and documentation together;
remove legacy DTOs, adapters, aliases, and compatibility branches. Reject unsupported
versions clearly instead of silently accepting or migrating them. Runtime `Entity` values, dense palette indices,
query order, Rust enum discriminants, and reflected component layout are not stable
persistence identities.

## Canonical pattern

```rust
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(transparent)]
struct SaveId(String);

#[derive(Debug, Deserialize, Serialize)]
struct SaveV3 {
    world_seed: u64,
    player: SaveId,
    actors: Vec<ActorV3>,
}

#[derive(Debug, Deserialize, Serialize)]
struct ActorV3 {
    id: SaveId,
    archetype: String,
    position: [f32; 3],
}
```

```text
live Bevy World
  -> validate/capture one logical revision
  -> current Save DTO with stable IDs
  -> encode + checksum envelope
  -> platform storage transaction

platform bytes
  -> size/magic/checksum validation
  -> require the current envelope/schema/content contract
  -> decode current DTO
  -> validate current DTO
  -> allocate entities, then resolve stable-ID references
  -> rebuild derived/runtime-only state
```

Never partially mutate the active world while bytes are still being decoded or
validated. Load into staging, validate, then commit or replace the gameplay world.

## Version the envelope and payload

Wrap encoded payload bytes with magic, format version, schema/content version,
payload length, codec/compression identifiers, and checksum. A checksum detects
accidental corruption; it does not prevent malicious tampering. Use authentication
or a signature when trust is part of the requirement.

Keep only current schema types and encoding/decoding code. Test current-version
fixtures plus rejection of unsupported versions, corrupt/truncated bytes, duplicated
IDs, and unknown required IDs. Rebuild generated artifacts when their owned format
changes. Do not deserialize an old version into today's struct using compatibility
aliases or permissive defaults to reproduce old semantics.

## Stable IDs and two-pass load

Use immutable domain IDs for saved objects, content, quests, items, and voxel block
types. During load:

1. validate ID uniqueness and all size/count limits;
2. spawn/allocate objects and build `SaveId -> Entity` or stable-ID -> dense-palette
   maps;
3. resolve relationships in a second pass;
4. reject or explicitly preserve unknown content according to policy;
5. rebuild caches, handles, physics state, tasks, diagnostics, and presentation.

## Storage is platform-specific

Native writes should use a temporary file in the destination directory, flush and
sync it as required, then atomically replace/rename the committed slot. Retain a
validated backup or two-slot generation when recovery matters. Do blocking file I/O
on `IoTaskPool`, poll the `Task` with `block_on(poll_once(..))`, and send the result
back to the main world.

Browsers have no ordinary save-file path. Use IndexedDB for game saves and blobs;
small preferences may use local storage. Handle asynchronous completion, quota,
eviction, private modes, tab races, export/import, and page termination. A "save
complete" UI state requires committed storage confirmation.

`SettingsPlugin` (cargo feature `bevy_settings`, off by default) targets user settings
with native/local-storage backends; it is not a general campaign/world save schema.

## Gotchas

- **World serialization boundary.** `DynamicWorldBuilder` extracts reflected entities
  and resources with allow/deny filters. Good for authored world assets, editor
  tooling, controlled snapshots, and short-lived internal formats. It does not create
  stable gameplay IDs, explicit schema rejection, corruption recovery, or transactional
  storage. Use an explicit DTO for durable player saves; if a filtered `DynamicWorld`
  is nested inside, version the surrounding contract, require its current version,
  and audit every reflected type.
- **`DynamicScene`/`SceneRoot` are gone (0.19).** Stale output spawns
  `SceneRoot(handle)` or builds `DynamicSceneBuilder`; 0.20 is `WorldAssetRoot`,
  `DynamicWorldRoot`, and `DynamicWorldBuilder::from_world(&world, &registry)`.
- **The builder takes a `&TypeRegistry` (0.19+).** Clone `AppTypeRegistry` out of the
  world and `.read()` it before borrowing the world for extraction.
- **`PartialReflect::to_dynamic` returns `Result` (0.20)**, and `FromType` became
  `CreateTypeData`. Custom reflect-driven converters must handle both.
- **`DynamicEnum::from` is deprecated (0.20)**; use `try_from`. `AssetId::invalid()`
  is deprecated too, so never persist an asset ID sentinel.
- **`Name` is `From<&'static str>` only (0.20).** Rebuild names on load with
  `Name::new(saved.to_owned())`.
- **`Resource` implies `Component` (0.19).** Reflected resources in a `DynamicWorld`
  are not entities; keep resource and component allowlists separate.

## Choose the relevant deep dive

| Problem | Read |
|---|---|
| Current DTO version, stable IDs, validation and rejection fixtures | [Schema versions and IDs](references/schema-migrations-and-ids.md) |
| Atomic native writes, browser storage, async state and recovery | [Native and browser I/O](references/native-and-browser-io.md) |
| Full snapshots, sparse deltas, compaction, `DynamicWorldBuilder` snippet | [Snapshots, deltas, and world serialization](references/snapshots-deltas-and-world-serialization.md) |

## Review checklist

- Save schema types are separate from live ECS/runtime components.
- Every persistent reference uses a documented stable ID.
- Only the current owned schema is implemented; unsupported versions are rejected.
- Decoder limits untrusted lengths/counts before allocation/decompression.
- Native power-loss and browser quota/termination failures leave a recoverable slot.
- Success is reported only after the platform commit completes.
- Snapshot/delta generations cannot be mixed accidentally.
- Any unsupported version fails clearly without overwriting the original.

## See also

- [`bevy-voxel-data`](../bevy-voxel-data/SKILL.md) — stable block IDs versus dense runtime palettes.
- [`bevy-testing`](../bevy-testing/SKILL.md) — deterministic current-format and failure-path tests.
- [`bevy-assets`](../bevy-assets/SKILL.md) — stable asset paths/labels and `WorldAsset` readiness.
- [`bevy-migration-0-19-to-0-20`](../bevy-migration-0-19-to-0-20/SKILL.md) — reflection and `Name` changes.
- [Bevy world serialization](https://docs.rs/bevy/0.20.1/bevy/world_serialization/index.html)
- [`DynamicWorldBuilder`](https://docs.rs/bevy/0.20.1/bevy/world_serialization/struct.DynamicWorldBuilder.html)
