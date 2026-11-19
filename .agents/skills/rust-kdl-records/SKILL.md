---
name: rust-kdl-records
description: "Read, write, edit, or profile KDL records in Rust using kdl, club-kdl, kdlite, or a project parser. Use for typed schemas, canonical writers, semantic round trips, or parser performance."
---

# Rust KDL records

This skill was authored for this bundle; it is not an official KDL or crate-maintainer skill.
Use the project's actual schema, KDL dialect, dependencies, and root instructions.
The skill does not require a particular crate, record architecture, or cache format.

## Establish the contract

1. Inspect Cargo.toml, Cargo.lock, record types, real fixtures, and reader/writer call sites.
2. Identify KDL v1 or v2 explicitly. Distinguish document syntax from the project's own schema version.
3. Determine whether the editor must preserve original formatting/comments or only record meaning.
4. Trace identity, references, optional fields, numeric precision, unknown fields, and duplicate handling.
5. Follow existing data/engine and VFS boundaries. Keep parser-specific AST types out of domain APIs unless there is a concrete reason to expose them.

Read [library-selection.md](references/library-selection.md) when choosing or replacing a parser.

## Read and write

- Parse and validate at the owning boundary; return contextual diagnostics with record/field location.
- Preserve distinctions the schema makes between absent, unchanged, explicit clear, deletion, and an empty value. Do not invent a patch language for a simple document.
- Preserve integer IDs exactly; do not route u64 IDs through f64. Verify floating-point and special-value policy against the schema.
- Make unknown-field handling explicit: retain allowed extensions or reject them. Never silently discard author data during a save.
- For semantic editing, use a deterministic writer with stable ordering, correct escaping, and controlled numeric representation. A source-preserving DOM is optional.
- If the schema uses a typed note field, preserve it as ordinary authoring data. Do not claim that it also preserves arbitrary comments or layout.
- Preserve unchanged files when the editor's save contract requires it. Commit complete valid output according to the project's normal persistence conventions.
- For first-party schema changes, follow AGENTS.md: replace obsolete paths and fixtures rather than adding compatibility fallbacks. Required support for an external KDL dialect is a separate contract.

## Check correctness and cost

- Check parse -> typed value -> write -> parse for semantic equality on representative records.
- Include real cases for Unicode/escapes, exact IDs, optional fields, nested records, errors, and unknown fields where supported. Use the official syntax suite when implementing a parser.
- Compare against the current implementation on the same corpus in release mode, with the same diagnostics and preservation requirements.
- Separate text parsing, AST-to-domain conversion, resolution/merging, I/O, writing, and allocation cost. Record corpus size, output equivalence, build settings, and peak memory where material.
- Consider a fast existing parser before writing another one. A benchmark from a library author is a lead, not a result for this project.
- Keep repeated runtime parsing and rebuilds proportional to changes. Use the project's existing cache/build conventions; do not introduce a new asset architecture merely because this skill was invoked.

Report the changed contract, actual checks, measurements, and remaining gaps.
