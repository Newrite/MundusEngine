# Engineering

Start with the [repository overview](README.md). Follow the map to the relevant crate, then its local source README. The [current state](docs/STATE.md) identifies deferred work and the scope of existing evidence.

- Read the relevant code and docs; understand contracts, responsibilities, and ownership.
- Reassess architecture as requirements and implementation evolve. Fix underlying design problems before adding workarounds. Refactoring, redesigns, dependency replacement, and forks are allowed.
- Prefer the smallest coherent solution over the smallest diff. Reuse existing logic, remove real duplication, and avoid speculative abstractions.
- Use idiomatic Rust and types that express valid states. Validate external inputs, handle errors explicitly, and choose collections for the actual workload.
- Verify behavior, review the resulting design, and measure performance claims. Keep docs current, remove obsolete code, preserve user changes, and report actual checks.
- Build production tooling for full-scale data: use bounded parallelism and incremental/resumable processing where useful; measure throughput and memory. Fixtures and batch sizes must not become domain limits. Keep heavy per-item computation in Rust/native code; use scripts for orchestration.

# Architecture and Performance

- Optimize end-to-end performance and frame-time stability against the target workload, not isolated metrics or minimum memory usage. Eliminate unnecessary work before optimizing its execution.
- Keep shared mechanisms and resource ownership coherent across consumers, including the game and editor. Avoid duplicate caches, repeated computation, uploads, allocations, and full-data scans on frame-critical paths.
- Treat memory as a performance resource. Separate demand, residency, and validity. Retain valid, reusable resources while memory allows; evict under actual or projected pressure, considering priority, size, reuse, and recreation cost. Respect in-flight work and safe retirement.
- Base resource limits on device capabilities, available memory, workload, and measured costs. Distinguish hardware/API limits and safety bounds from tunable budgets. Prefer shared pressure management and flexible quotas over isolated hard caps that cause avoidable churn. Do not turn API defaults, test limits, or unused local quotas into engine constraints.
- Keep correctness and scalability in both the ordinary and fallback paths. Prefer efficient production defaults over narrow optimized exceptions that revert to expensive work. Reuse valid work across views and frames where appropriate.
- Treat LODs, proxies, and temporal reuse as intentional quality-performance trade-offs. Evaluate perceptual quality, temporal stability, and net performance at the intended distance and use case. Distinguish correctness invariants from quality heuristics; do not require exact visual equivalence unless specified or confuse a permitted approximation with a correctness failure. Validation and eligibility checks must not negate the optimization they protect.
- Design for variable hardware capabilities and arbitrary content scale. Fixed allocation granularity must not become fixed system capacity. Adapt resource usage to runtime budgets and workload.
- Keep rendering quality parameters, including LOD/HLOD distances, hysteresis, and shadow distances, explicitly configurable. Separate correctness fixes, architectural optimizations, and quality-policy changes. Changes to established default quality profiles require explicit justification and user approval.
- Use identical effective quality settings for matched performance comparisons and record them in benchmark provenance. Do not change quality settings to hide defects or improve benchmark results.

# Startup and Derived Data

- Use explicit sequential startup stages: engine/VFS initialization, effective content and mod resolution, derived-cache validation, derived-resource generation, world initialization, initial world streaming, first fully loaded world frame. Complete each stage before starting dependent stages. Do not overlap startup preprocessing with ordinary world streaming or scene materialization. Measure startup stages separately.
- Automatically generate missing or stale derived world and asset data before world streaming. Persist optimized products and catalogues; validate them against effective mounted content and recipe versions. Reuse valid products and rebuild only affected dependencies. Installing, removing, or updating mods must not require external preprocessing tools.
- Stream prepared, runtime-optimized representations. Keep generation, simplification, conversion, and expensive source validation in preprocessing, not ordinary acquisition, binding, or rendering. Remove superseded runtime derivation and redundant preparation paths; retain necessary readiness and resource-lifetime checks. Do not materialize expensive source representations merely to acquire or activate valid derived products.
- Apply gameplay frame-time budgets only after the first fully loaded world frame has been presented (the required initial working set, not the entire world). During startup preprocessing, cache population, and initial world loading, optimize total time to readiness and throughput. Use available parallelism and device resources within safe memory limits; keep the loading interface responsive. Do not spread startup work over gameplay frames to satisfy gameplay budgets.
- Share generation algorithms, formats, dependency validation, and persistent caches between Game, Editor, and optional offline tools. Support automatic incremental rebuilding and explicit rebuilds in the Editor. Pre-generated distributed products may accelerate startup but must not be mandatory. If required preprocessing is too expensive, optimize it and report the measured limitation instead of silently moving it into ordinary streaming.

# Production Integration and Acceptance

- Build general, data-driven mechanisms, not optimizations hardcoded to a test scene, asset list, camera pose, or benchmark route. Fixtures validate architecture; they must not define it.
- Integrate features into the ordinary production path and validate at representative scale. An isolated proof, opt-in pilot, or successful unit test is not full feature completion. Report incomplete integration explicitly.
- Use matched, representative measurements to establish causality for performance changes. Investigate material regressions and their causes; weigh measured costs and benefits against the goal instead of rejecting every measurable difference. Do not hide correctness failures or regressions.
- Keep implementation tasks focused on the current goal and its acceptance criteria. Keep planning, instrumentation, tests, and reviews proportional to risk. Stop repeating experiments once evidence is sufficient. Prioritize proven bottlenecks over incidental metrics; do not expand unrelated scope.

# Reference-Guided Engineering

- Use `materials/README.md` and `docs/references/INDEX.md` as active engineering reference indexes. At the start of architectural research, inventory `examples/` and `materials/`, identify relevant implementations and research, and inspect them before choosing a design. Consult these references before significant engineering decisions.
- Inspect actual source code and relevant Git history, performance reports, issues, and fixes, not merely README files. Understand algorithms, data structures, ownership, scheduling, resource lifecycles, and measured trade-offs. Record the relevant revisions and source locations in research handoffs.
- Revisit relevant references when entering a new implementation phase, discovering a bottleneck, encountering unexpected results, or when repeated attempts fail to produce meaningful progress.
- Do not assume the existing MundusEngine architecture is the best available approach. Reconsider underlying mechanisms when established implementations or research suggest a more effective design.
- Treat external implementations as technical references, not mandatory architectural templates. Their assumptions, limitations, hardware targets, budgets, and experimental conditions are not project requirements.
- Use references selectively and proportionally to the task. Do not repeatedly read unrelated materials or produce unnecessary research reports. Preserve only technical insights that remain relevant to the current project.
- Resolve ignored reference directories from the primary checkout when working in linked Git worktrees. Do not duplicate the reference library into individual worktrees.

# External References and Dependencies

- Proactively discover and obtain relevant external research, technical documentation, and source implementations when the existing reference library is insufficient. Agents may clone relevant repositories into the primary checkout's ignored `examples/` directory and add useful technical materials to `materials/` without separate confirmation.
- Do not limit architectural decisions to the public APIs or existing capabilities of dependencies. Extend, modify, replace, or locally fork libraries when necessary to implement functionality, improve architecture, eliminate bottlenecks, or achieve project performance and quality requirements.
- Prefer coherent changes at the appropriate architectural layer over unnecessary workarounds imposed by dependency limitations.
- Keep production dependency forks and patches reproducible and integrated through Cargo. Preserve upstream provenance, licenses, and attribution. Document the purpose and relevant contracts of local modifications concisely in `vendor/README.md`.
- Keep reference checkouts separate from production dependencies. Update the relevant reference indexes when adding lasting resources. Do not commit external reference repositories or downloaded research materials into the main repository.
- Respect upstream license terms. Do not publish external forks or modify upstream repositories without explicit authorization.

# Documentation and Navigation

- Keep documentation concise, current, and focused on lasting project knowledge.
- Use progressive disclosure: start from the repository overview and read subsystem documentation only as needed.
- Maintain short local README files describing module responsibilities, source layout, and non-obvious contracts.
- Document why non-obvious decisions were made. Avoid restating implementation details that are evident from the code.
- Keep a single authoritative definition of each requirement and architectural contract.
- Remove obsolete plans, superseded documentation, temporary investigation notes, and completed task journals. Use Git history for historical recovery.
- Update relevant documentation when changing implementation or architectural contracts. Do not maintain parallel descriptions of the same system.
- Do not accumulate historical benchmark results, experiment reports, completed implementation plans, or development journals in permanent project documentation. Retain current requirements, reusable verification procedures, and lasting technical knowledge.
- Establish fresh, representative performance baselines when needed. Historical measurements and experimental outcomes are not permanent architectural constraints.

# Data

- Keep authored content and configuration separate from engine behavior. Installed Records come from the active profile's package manifests and MREC files. Asset reads use the VFS. [Portable layout](docs/records-installation.md)
- For Records changes, keep the shared store schema-driven and borrow effective definitions from the accepted snapshot. Gameplay types and prepared resources belong to their consumers. Preserve record identity across overrides and shared preparations. [Records contracts](crates/mundus-records/README.md) · [Runtime API](crates/mundus-records/src/resident.md) · [Material preparation](docs/records-materials.md)

# Versions

- When bumping a first-party protocol, schema, format, or API version, support only the new version. Update producers, consumers, fixtures, and docs together; delete old-version code and compatibility-only tests, including obsolete readers/writers, branches, migrations, aliases, and shims. Reject outdated input explicitly and regenerate derived caches. This policy does not remove required support for external formats.

# Agent Workflow

- Use headless for automated GPU checks and launch interactively only on explicit user request.
- Use native Codex subagents for delegation and review. Do not invoke external agent harnesses or orchestration services unless explicitly requested by the user.
- Treat skills and reference materials as advisory guidance, not as authoritative project requirements. Project-specific contracts and current user instructions take precedence.
- Keep temporary execution journals outside tracked project documentation. Consolidate lasting decisions into the relevant documentation and discard completed task state.
