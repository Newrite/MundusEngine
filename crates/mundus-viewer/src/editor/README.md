# Viewer editor

[editor.rs](../editor.rs) coordinates the authoring session, Egui panels, edit
commands, and the separate writable user layer. [World editor model](../../../mundus-world/src/README.md)

- [hlod.rs](hlod.rs) stages derived products from current effective placement
  pages. [Editor HLOD](hlod/README.md)
- [lighting.rs](lighting.rs) edits the runtime lighting profile. The authored
  sun remains world data saved through the world editor. [Profile validation](lighting/README.md)
- [texture_retention.rs](texture_retention.rs) edits the streaming retention
  profile used by the texture owner.
- [viewport_pick.rs](viewport_pick.rs) resolves intentional viewport clicks
  against the live camera and room. Panel events and scene revisions can
  invalidate a pending click. [Gesture tests](viewport_pick/README.md)
- [tests.rs](tests.rs) exercises widgets, placement identity, saved layers, and
  edit propagation.
