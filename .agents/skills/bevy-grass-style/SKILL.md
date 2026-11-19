---
name: bevy-grass-style
description: Use only when integrating or modifying the GEMI/bevy-grass crate or its fork, especially its WESL shaders, CPU shader twins, layouts, style data, render features or profiling. Adapt the upstream examples to the actual checkout; this is not a general Rust house-style skill.
---

# bevy_grass integration and fork reference

This is an adapted upstream skill for `GEMI/bevy-grass`. Its pinned source describes
a Bevy 0.20 grass/foliage renderer with WESL shaders and CPU shader twins; version
numbers and source paths below describe that snapshot, not required project choices.
Read the actual crate's manifest, lockfile, sources and relevant documentation before
applying a pattern. Paths such as `src/`, `docs/`, and `tools/` are relative to the
bevy-grass checkout; those source files are not bundled inside this skill.

Use existing contracts while they remain part of the implementation. Forks, dependency
changes, unsafe-code policy changes and redesigns are available when the task requires
them; update the affected invariants and validation together. Root `AGENTS.md` and the
user's task govern project policy. Do not install upstream hooks or agent settings.

## Before you write

1. Read the module you are changing, its `tests/mod.rs` neighbour, and, for
   anything the GPU does, its WESL twin (see [Twins](#rust--wesl-twins)).
2. Read the relevant `docs/` page as evidence of the current contract: `api.md`
   (items), `design.md` (why it is fast), `terrain.md`, `styles.md`,
   `settings.md`, `editing.md`, `trampling.md`, `wind.md`, `rendering.md`,
   `presets.md`, `tooling.md`, `performance.md`, `testing.md`, `roadmap.md`.
3. Search before adding a helper (`rg 'fn name' src`). Table rebuilds, packing
   and the CPU models already exist; two copies drift.
4. Check Bevy APIs against the version resolved by the actual checkout, using its
   dependency source or matching official documentation. Render internals change
   between releases; adapt versioned examples before using them.
5. State a reasonable assumption and the relevant tradeoff for an ambiguous design;
   ask only when missing information materially blocks the task.

Touch only what the task needs. Do not reformat, reword or "improve" nearby
code and comments; unrelated cleanups belong in their own change.

## Lints

Read the actual `Cargo.toml` lint table and CI before selecting checks. The upstream
checkout has `python tools/lint.py` for feature-specific linting; inspect that tool
before running it if present. Do not assume an agent Stop hook or a particular CI
configuration is installed in this project. Upstream examples:

- Upstream uses `unsafe_code = "forbid"` and Bevy safe GPU APIs. Respect the
  actual crate lint configuration while working within that design. If the task
  requires changing the policy, justify and implement the change explicitly,
  including the invariants and validation needed by any unsafe code.
- No blanket `allow`. A targeted override is
  `#[expect(lint, reason = "...")]`, and the reason names the tradeoff
  (`clippy::type_complexity` on Bevy queries, `manual_midpoint` in
  `src/shader_model.rs`). Use `#[allow(lint, reason = "...")]` only where an
  `expect` cannot be fulfilled everywhere it compiles, such as
  `examples/common/mod.rs`, whose helpers each example uses a different
  subset of.
- `cast_*`, `float_cmp`, `needless_pass_by_value` and `struct_excessive_bools`
  are allowed crate-wide for graphics maths, exact float comparisons and
  Bevy's by-value system parameters. Do not extend that list without a reason
  next to it in the table.
- `lint.py` checks the library alone per feature set because tests and
  examples turn on `debug`: code only `debug` or tests use looks used to
  `--all-targets` and dead to a game. Gate it with `#[cfg(...)]`, not an
  `allow(dead_code)`.

## Rust ↔ WESL twins

The GPU decides where blades grow and how they move; Rust has to reproduce it
exactly for tests, for `GrassSampler`, and for the CPU-side tables. Two
modules hold the Rust side:

- `src/shader_model.rs` — the runtime CPU model: hashes, the blue-noise tile,
  chunk layout, distance LOD, the clump, tuft and gust tables.
- `src/mirror.rs` — `#[cfg(test)]` only: the oracle for placement, thinning,
  wind, the blade curve, species and variation, which the unit tests and the
  GPU readback test compare against.

Rules:

- A twin is marked on both sides: `/// Twin of \`mirror::hash\`.` in WESL,
  "The WESL twin is `TRAMPLE_TEXELS`" in Rust. A new twin gets both markers.
  A marker names the module the twin lives in now (`shader_model::hash`, not
  `mirror::hash`) and the function's current name; moving or renaming a twin
  updates the markers that point at it (`rg 'twin' src`).
- Change one side and you change the other in the same commit: functions,
  constants (`clock::TIME_PERIOD` ↔ `TIME_PERIOD`, `trample::TEXELS` ↔
  `TRAMPLE_TEXELS`) and data layouts.
- Keep the arithmetic identical, including the order of operations and
  integer wrapping. Do not let clippy or a "cleaner" formula rewrite the Rust
  side; that is what the `manual_midpoint` expects are for.
- A `ShaderType` struct that says "Mirrors `Frame` in `common.wesl`" has the
  same fields in the same order and types as the WESL struct. Add a field to
  both, or the uniform silently reads garbage.

## WESL shaders

- Each file opens with `//! bevy_grass::shaders::<name> — <what it does>` and
  says which passes use it. Keep that header true.
- A library module is registered with `load_shader_library!`, an entry-point
  shader with `embedded_asset!`, in the `build` of the plugin that uses it:
  `GrassPlugin` (`src/lib.rs`) for the grass passes, `FarGrassPlugin`
  (`src/far.rs`) for `far_ground.wesl`. A new file that is not registered
  fails only at runtime.
- `common.wesl` holds layouts and pure functions only, no bindings.
- `bevy_bridge.wesl` is the only grass shader that imports `bevy_pbr` or
  `bevy_render`; the others reach Bevy's view, lights, `PbrInput`, G-buffer
  and prepass conventions through its functions, so a Bevy port edits one
  shader. `far_ground.wesl`, a `StandardMaterial` extension, is the one
  exception. Add what a shader needs from Bevy to the bridge, in grass's
  terms, rather than importing it.
- Shaders compile when the pipeline is created, not at `cargo build`. A broken
  shader draws no grass, logs an `ERROR` and otherwise looks like a large
  speed-up. After a shader change, run an example and read the log, then the
  GPU tests (`cargo test -- --ignored gpu`) and the goldens.

## Documentation

- Public types, functions, methods and consts: one summary line (under ~15
  words), a blank line, then the extended explanation. The summary is what
  docs.rs shows in its item lists. `GrassStyle::from_ron` / `to_ron` in
  `src/style_file.rs` are the shape to copy. Field docs never appear in those
  lists and may open with a longer paragraph (`GrassSettings`' fields do).
- `# Errors` on every fallible public function, naming the conditions;
  `# Panics` on anything that can panic, saying why it cannot in practice. No
  boilerplate sections for conditions that cannot happen.
- Examples are doctests: `no_run` when they need a window, a GPU or an asset
  server, never `ignore`.
- Module docs (`//!`) say why the module exists and what cost it avoids, not
  what it contains. `src/packed.rs` and `src/lib.rs` are the models.
- Comments explain why. A comment that restates the code is noise. A
  hardcoded number (cell size, capacity, readback interval) gets a named
  constant or a comment saying why that value and what breaks if it changes.
- Prose is British: colour, centre, behaviour, grey. Identifiers follow Bevy
  (`Color`, `center`). Do not respell either.
- No compliance markers such as `// Rust guideline compliant <date>`.

## Public API

- Public components, resources and assets derive `Reflect` with
  `#[reflect(Component)]` / `#[reflect(Resource)]` / `ReflectAsset`, are
  registered, and get a row in `docs/api.md` (or the docs page `api.md`
  points to, such as `terrain.md` for far grass). A public item missing any
  of the three is unfinished.
- Register in `register_types` (`src/lib.rs`) when `GrassPlugin` owns the
  type, or in the `build` of the plugin that adds it when that plugin can be
  left out or is feature-gated (`GrassDebugPlugin`, `GrassDiagnosticsPlugin`).
  An asset needs `register_asset_reflect` as well as `register_type`; Bevy's
  `MaterialPlugin` registers neither for a material.
- Every public item is re-exported by name from the crate root. The prelude
  (`pub mod prelude`, `src/lib.rs`) holds what a game names in its own code:
  plugins, components, resources, assets, settings, messages and system sets.
  Error types, asset loaders, sub-structs of a resource (`TableStats`,
  `GpuStats`, `EditStats`), GPU data (`FarGrassUniform`), gizmo groups and
  diagnostic paths stay at the root only. No glob re-exports, no third
  import path, no per-module prelude.
- `Debug` on all public types; `Clone`, `Copy`, `PartialEq`, `Default` where
  they make sense. Components use `#[require(...)]` for what they need
  (`GrassField` requires `Transform` and `Visibility`).
- Public fields plus `Default` (and named consts such as `GrassStyle::MEADOW`
  or `GrassSettings::ULTRA`) are preferred over builders. Consuming `with_*`
  setters next to public fields are fine for a value usually written inline
  (`GrassStyle::with_density`, `GrassEdit::with_strength`,
  `FarGrass::with_fade`); they never replace the field. A constructor that
  does real work stays inherent (`GrassField::new`, `FarGrass::new`), and one
  that enforces an invariant returns `Result`.

## Failure policy

- Library code returns `Result`; a panic means a bug in the caller or in us.
  `GrassStyleFileError` and `GrassStyle::from_ron` are the pattern.
- `.expect("a sentence saying why this cannot fail")` is acceptable where the
  invariant is local and checked by construction (`src/style_file.rs`,
  `src/render/bevy_glue.rs`). No bare `unwrap()` or `panic!()` outside tests
  and `src/render/gpu_test/`.
- Validate at the edge and keep rendering: clamp in the render world and
  report through `GrassSettings::problems()` + `warn_about_settings`
  (`src/lib.rs`). Never panic a game over a setting.
- No `println!`, `dbg!` or `eprintln!` in library code. Use `warn!` /
  `info!`, start the message with `bevy_grass: `, name the type and entity,
  say what to do instead, and log once per change, not per frame.

## Tests

- Unit tests live in `src/<module>/tests/mod.rs` next to the module, never
  in a `tests.rs` file: crates.io counts lines of code in any path without
  `tests/` in it, so a `tests.rs` inflates the crate's reported size. A
  single-file module with no folder of its own may keep a short inline
  `#[cfg(test)] mod tests` instead (`src/shader_model.rs`,
  `src/wind/clock.rs`); once it grows past a screen, move it to a
  `tests/mod.rs`. `tests/` holds golden PNGs and its README only, and GPU
  harnesses are examples (`examples/golden.rs`, `examples/bench.rs`);
  `tests/README.md` says why.
- Add or update regression coverage for meaningful behavior risks. For a twinned
  function, check CPU/GPU agreement; for a GPU-path change, use the relevant readback
  tests when the environment supports them (`cargo test -- --ignored gpu`).
- Incremental table updates must equal a rebuild from scratch after every
  kind of change; existing tests assert this, keep them passing and extend
  them for a new kind of change.
- Golden images identify the renderer (`cargo run --example golden -- --bless`).
  Compare against the intended visual change and capture evidence before updating
  them; do not hide regressions by hand-editing or copying unrelated baselines.
  Existing task authorization covers the intended change.

## Performance

Read existing performance evidence in `docs/performance.md` when present; previously
measured ideas can save repeated work. Choose a representative case for the current
change, measure the relevant CPU/GPU costs, and report both improvements and limits.

- Measure with `tools/bench_ab.py`: build each variant
  (`cargo build --example bench`), `snapshot` it, then `run` interleaved
  paired rounds (add `nograss` for the baseline) and `report` against the
  reference. About 4 rounds resolve 5%; a pass is roughly 10 minutes.
- Judge as a share of grass cost (reference minus `--no-grass`), at p50 and
  p95, in both scenes (perspective and the ARPG camera).
- Use the task's acceptance budget when one exists. Otherwise choose and state a
  relevant metric, compare like-for-like runs, and report the tradeoff; do not invent
  a mandatory percentage threshold or stop for routine permission.
- One idea per variant. Do not build while a bench runs. Compare pass times
  only within one run; they drift between sessions.
- Record useful before/after evidence in the project's chosen performance notes.
- Upstream's `tools/bench_240.py` uses `tools/reference-machines.json`. Use it only
  when that gate is required for the current checkout and hardware is available;
  otherwise report which representative measurement was possible.

Code shape for hot paths:

- Avoid repeated hot-path allocations where measured costs justify it: reuse
  buffers or share immutable packed data as appropriate. Do not introduce semantics
  that depend on unspecified `HashMap` iteration order.
- Rebuild tables on change, not per frame (`GrassSystems::DetectChanges`,
  then `Edit`, then `Rebuild`). A style-only change must not re-read masks or
  heightmaps.

## A new style or look term

A new look term (a field of `GrassStyle` or `GrassBlade` the shaders read)
touches, in one commit:

1. `src/style.rs`: the field, its doc, its value in `Default` and in every
   preset that should use it (`src/presets/`).
2. `src/style_file.rs`: the current field in the macro's field list. For a
   project-owned schema bump, update all readers/writers, presets and fixtures,
   reject obsolete versions, and delete old aliases and compatibility branches.
   Do not preserve the old field name merely for backward compatibility.
3. `src/gpu_layout.rs`: where it goes in `FieldGpu` (a free component of an
   existing `Vec4` before a new one), filled in `fields.rs`.
4. `src/shaders/common.wesl`: the same slot in `Field`.
5. `src/shaders/look.wesl` (or `blade.wesl` for geometry): the term, behind a
   `GRASS_*` definition and a `LookFeatures` bit if it is optional.
6. `src/mirror.rs`: the CPU twin, if the term changes placement, shape or
   colour that a test reads back.
7. `docs/styles.md`, `CHANGELOG.md` (with `..default()` for literals) and a
   golden update after checking that the images match the intended change.

## Changes to the look

Evaluate visual quality as well as frame time. For an intended visual change,
compare representative before/after captures and meaningful image differences,
then update relevant goldens and documentation. Continue work already authorized
by the task; no extra yes/no approval is imposed by this skill. Use the project's
chosen capture tools and artifact limits rather than upstream's machine-specific
recording workflow.

## Dependencies and features

- For a new dependency, explain why it helps the task and check the actual project's
  version, platform and license constraints. Use existing dependency checks when
  configured.
- Inspect Cargo feature unification with the consuming game and avoid unintended
  feature expansion. If the fork needs new Bevy features, make that dependency
  choice explicit and verify the resulting build; examples can use dev-dependencies.
- Keep features additive where feasible; verify the actual purpose of `debug` and
  other feature groups instead of freezing upstream's exact feature layout.
- The physics bridges (`rapier`, `avian`) must match the game's engine
  version and keep `default-features = false`. Bumping one is a breaking
  change and goes in the CHANGELOG as such.

## Same change, same commit

A user-visible change updates, together:

- the `docs/` page that describes it (and `docs/api.md` for a new item),
- `CHANGELOG.md`, newest first, saying what to write instead for a breaking
  change,
- the prelude and `Reflect` registration, and an example if it is new API,
- both sides of any twin it touches,
- a test that would fail without the change.

## Editing files from scripts

Use the actual repository's encoding and `.gitattributes` rules. When a Python
helper edits UTF-8 files, specify encoding and newline handling explicitly. Check
raw bytes if line endings matter; avoid accidental escaping when generating Rust
string literals.

## Verify before saying done

Use the current checkout's required gates and the checks relevant to the change.
The following are upstream examples, not a mandatory matrix for every task; inspect
scripts before using them and skip unavailable tools with a clear explanation:

```bash
cargo fmt --check
python tools/lint.py                      # clippy -D warnings, every feature set
cargo test
cargo test --features rapier
cargo test --features avian
cargo test --example bench
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --all-features
cargo +1.97.1 check --all-targets --all-features    # MSRV
typos && cargo machete && cargo deny check
```

When relevant, syntax-check changed tools, use the GPU readback suite for GPU-path
changes and compare rendered goldens for visual changes. Follow configured API
checks, documenting intentional breaking changes and updating callers; compatibility
checks do not prohibit a fork from making a deliberate breaking change.

Report anything you could not run (GPU suites, goldens, the 240 Hz gate)
instead of claiming it passes.

## Deliberate deviations

These are upstream choices that explain the existing implementation. Preserve
relevant invariants during routine edits; change them deliberately when redesign is
part of the task:

- **`prelude` exists.** It is how Bevy users import a plugin crate;
  `docs/api.md` calls it the front door.
- **Bevy types in public signatures** (`Vec2`, `Handle<T>`, `Assets<T>`,
  `Color`). Wrapping them would fight the engine and break reflection,
  scenes and inspectors.
- **Unit tests under `src/`**, GPU harnesses as `examples/`, for the reasons
  in `tests/README.md`.
- **Prose-heavy rustdoc and `docs/`.** The measured "why" is the value: the
  crate's selling point is the numbers in `docs/design.md` and
  `docs/performance.md`. Do not enable `too_long_first_doc_paragraph`.
- **Exact float comparisons and `as` casts** in the maths and twins: the CPU
  side must match the GPU bit for bit.
- **Upstream forbids `unsafe`.** Check the actual fork policy and the code being
  validated before deciding whether unsafe-specific tooling is relevant.
- **Bevy features coupled to the consuming game's build**, as documented in
  `Cargo.toml`.
