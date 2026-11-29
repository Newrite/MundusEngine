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
- Treat LODs, proxies, and other approximations as intentional quality-performance trade-offs. Evaluate perceptual quality, temporal stability, and performance at the intended distance and use case. Do not require pixel-perfect equivalence unless explicitly specified. Never confuse a permitted approximation with a correctness failure.
- Design for variable hardware capabilities and arbitrary content scale. Fixed allocation granularity must not become fixed system capacity. Adapt resource usage to runtime budgets and workload.
- Distinguish correctness invariants from quality heuristics.
  Approximation and temporal reuse must be evaluated by their
  intended perceptual quality and net performance benefit,
  not exact equivalence to the original representation.
  Validation and eligibility checks must not negate the
  optimization they protect.
-Rendering quality parameters, including LOD distances, HLOD eligibility distances, hysteresis, shadow distances, and other user-adjustable quality thresholds, must remain explicitly configurable.

Do not silently change established benchmark quality settings to resolve rendering defects or improve performance measurements.

Separate correctness fixes, architectural optimizations, and intentional quality-policy changes.

Use identical effective rendering settings for matched performance comparisons and record them in benchmark provenance.

Changes to established default quality profiles require explicit justification and user approval.

-Derived world and asset data must support automatic generation and incremental regeneration by the game itself.

Installing, removing, or updating mods must not require ordinary users to run an external cooker, LOD generator, editor, or preprocessing utility.

Game, Editor, and optional offline cooking tools should reuse the same generation algorithms, product formats, dependency validation, and persistent caching infrastructure.

Pre-generated products are optional startup accelerators, not mandatory runtime prerequisites.

Choose between startup generation and background generation based on measured execution cost and practical gameplay requirements.

# Production Integration and Acceptance

- Build general, data-driven mechanisms, not optimizations hardcoded to a test scene, asset list, camera pose, or benchmark route. Fixtures validate architecture; they must not define it.
- Integrate features into the ordinary production path and validate at representative scale. An isolated proof, opt-in pilot, or successful unit test is not full feature completion. Report incomplete integration explicitly.
- Use matched, representative measurements to establish causality for performance changes. Investigate material regressions and their causes; weigh measured costs and benefits against the goal instead of rejecting every measurable difference. Do not hide correctness failures or regressions.
- Keep planning, instrumentation, tests, and reviews proportional to risk. Stop repeating experiments once the evidence is sufficient to make the decision. Prioritize resolving the largest proven bottlenecks and completing the current goal over polishing incidental metrics or expanding scope.

# Reference-Guided Engineering

- Use `materials/README.md` and `docs/references/INDEX.md` as active engineering reference indexes throughout development. Consult the relevant local materials and reference implementations before significant architectural, algorithmic, rendering, streaming, or performance decisions.
- Inspect relevant primary sources and actual implementation details, not merely their summaries or README files. Understand the algorithms, data structures, ownership, scheduling, resource lifecycles, and performance trade-offs before deciding how they apply to MundusEngine.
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

- Use data-driven design: keep authored data separate from the engine in records accessed through a VFS. Engine code implements behavior and mechanisms; content and configuration belong to data.

# Versions

- When bumping a first-party protocol, schema, format, or API version, support only the new version. Update producers, consumers, fixtures, and docs together; delete old-version code and compatibility-only tests, including obsolete readers/writers, branches, migrations, aliases, and shims. Reject outdated input explicitly and regenerate derived caches. This policy does not remove required support for external formats.

# Agent Workflow

- Use native Codex subagents for delegation and review. Do not invoke external agent harnesses or orchestration services unless explicitly requested by the user.
- Treat skills and reference materials as advisory guidance, not as authoritative project requirements. Project-specific contracts and current user instructions take precedence.
- Keep temporary execution journals outside tracked project documentation. Consolidate lasting decisions into the relevant documentation and discard completed task state.
