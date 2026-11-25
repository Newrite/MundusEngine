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

# Production Integration and Acceptance

- Build general, data-driven mechanisms, not optimizations hardcoded to a test scene, asset list, camera pose, or benchmark route. Fixtures validate architecture; they must not define it.
- Integrate features into the ordinary production path and validate at representative scale. An isolated proof, opt-in pilot, or successful unit test is not full feature completion. Report incomplete integration explicitly.
- Use matched, representative measurements to establish causality for performance changes. Investigate material regressions and their causes; weigh measured costs and benefits against the goal instead of rejecting every measurable difference. Do not hide correctness failures or regressions.
- Keep planning, instrumentation, tests, and reviews proportional to risk. Stop repeating experiments once the evidence is sufficient to make the decision. Prioritize resolving the largest proven bottlenecks and completing the current goal over polishing incidental metrics or expanding scope.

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
