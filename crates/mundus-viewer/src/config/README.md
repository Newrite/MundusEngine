# Viewer profiles

[config.rs](../config.rs) owns settings for an application run. Its CLI
overrides win per explicit field over the JSON profile. Unknown JSON fields
are rejected before opening a world.
[Example JSON](../../../../config/viewer.json)

- [lighting.rs](lighting.rs) defines requested lighting controls and reports
  the applied camera settings and reasons for unavailable effects.
- [quality.rs](quality.rs) opens the lighting preset catalog and selected
  profile. Explicit launch lighting wins over the editor profile, followed
  by the mounted profile and the built-in Low default. Saved observations
  describe the previous device. Current capability checks run on open.
- [texture_retention.rs](texture_retention.rs) reads the authored and editor
  texture retention settings shared by the runtime and the editor panel.
