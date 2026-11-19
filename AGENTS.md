# Engineering

- Read the relevant code and docs; understand contracts, responsibilities, and ownership.
- Reassess architecture as requirements and implementation evolve. Fix underlying design problems before adding workarounds. Refactoring, redesigns, dependency replacement, and forks are allowed.
- Prefer the smallest coherent solution over the smallest diff. Reuse existing logic, remove real duplication, and avoid speculative abstractions.
- Use idiomatic Rust and types that express valid states. Validate external inputs, handle errors explicitly, and choose collections for the actual workload.
- Verify behavior, review the resulting design, and measure performance claims. Keep docs current, remove obsolete code, preserve user changes, and report actual checks.
- Build production tooling for full-scale data: use bounded parallelism and incremental/resumable processing where useful; measure throughput and memory. Fixtures and batch sizes must not become domain limits. Keep heavy per-item computation in Rust/native code; use scripts for orchestration.

# Data

- Use data-driven design: keep authored data separate from the engine in records accessed through a VFS. Engine code implements behavior and mechanisms; content and configuration belong to data.

# Versions

- When bumping a first-party protocol, schema, format, or API version, support only the new version. Update producers, consumers, fixtures, and docs together; delete old-version code and compatibility-only tests, including obsolete readers/writers, branches, migrations, aliases, and shims. Reject outdated input explicitly and regenerate derived caches. This policy does not remove required support for external formats.
