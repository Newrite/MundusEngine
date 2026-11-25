# Project agent resources

[AGENTS.md](../AGENTS.md) defines workspace policy. Open the [repository map](../README.md) for crate and subsystem navigation. Skills are selected by task. [Skill sources and license notices](../docs/references/SKILL-SOURCES.md)

- [Bevy router](skills/bevy/SKILL.md) selects a specific Bevy skill. Check the resolved engine source and local fork before applying upstream examples. [Dependency patch map](../vendor/README.md)
- Rust, engineering and UX skills live beside the Bevy skills. Their examples and references are read when an assignment needs the corresponding technique.
- [Pragmatic orchestration](skills/pragmatic-orchestration/SKILL.md) describes delegation and independent review when authorized. [Coordinator Mode](skills/coordinator-mode/SKILL.md) applies on explicit request.
- Codex reads the current root policy at context restoration and subagent startup. The hook resolves the active checkout through Git, so each worktree uses its own `AGENTS.md`. [Hook configuration](../.codex/hooks.json)
