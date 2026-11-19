# KDL library selection

Checked 2026-11-19. Verify API details against the version locked by the project.
These are selection notes and source links, not a promise of identical performance across datasets.

| Library | Useful role | Important distinction |
| --- | --- | --- |
| kdl / kdl-rs | Format/comment-preserving document editing | Retaining document structure and source details is useful when source fidelity is required. It is not automatically the best bulk typed-record path. |
| club-kdl | Typed KDL v2 read/write with derive support | Since 0.13 it has its own semantic parser; it is not merely a wrapper around kdl-rs. Ordinary typed round trips normalize text and discard arbitrary comments/layout. |
| kdlite | KDL v2 streaming or lightweight DOM parsing | It does not preserve formatting; DOM types implement Display for KDL output. Typed record mapping and canonical writer policy remain application work. |

## Decision procedure

1. If exact source preservation is required, inspect the original document editing path and its supported edit operations.
2. If only meaning must survive, compare a semantic parser/typed mapping and a canonical writer.
3. Retain the current library when it already meets the workload and fidelity requirements.
4. Measure the full path on project files, including diagnostics, numeric conversion, validation, and allocations.
5. If implementing a custom parser, specify the supported dialect and run syntax conformance and robustness tests. Do not quietly label a partial custom language as fully conforming KDL.
6. Format version and schema version are independent. Do not add a v1 fallback to a v2-only application by accident.

club-kdl 0.17 also exposes an optional edit feature for changes to existing values while preserving surrounding text. It is narrower than arbitrary lossless tree rewriting; inspect the API before relying on it.

A typed note field can be preserved by an ordinary serializer. Whether notes participate in runtime data or compiler invalidation is a project schema decision.

## Primary sources

- KDL specification and implementation list: https://kdl.dev/
- Official KDL specification repository: https://github.com/kdl-org/kdl/tree/89c1087d5e7f530de328f18b6a0fad54ca8ea227
- kdl-rs: https://github.com/kdl-org/kdl-rs/tree/443af89348ed63c2392f95eb1985211e77983de3
- kdl API: https://docs.rs/kdl/latest/kdl/
- club-kdl: https://github.com/chronista-club/club-kdl/tree/144bee97a975fa4cad654cd12b2ac4c089518547
- club-kdl API: https://docs.rs/club-kdl/latest/club_kdl/
- kdlite: https://github.com/ferronweb/kdlite/tree/3addb2a1320dcbc06e67d842e9a9fcb26441afbd
- kdlite API and author benchmark: https://docs.rs/kdlite/latest/kdlite/

No upstream SKILL.md was found in the inspected trees. Repository-specific AGENTS.md/CLAUDE.md files were not imported as portable library skills.
