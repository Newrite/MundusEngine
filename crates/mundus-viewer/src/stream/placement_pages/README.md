# Placement page coverage

[placement_pages.rs](../placement_pages.rs) owns current prepared page draws.
The game and editor share page admission and presentation. Readiness follows
the accepted page identity and its prepared draw owners.
The page queue serves the direct camera's geometry before pages required only
by a secondary view or by shadows. All consumers retain their coverage demand.
After the main room prepares its view, each page leaves pipeline warmup when
its own draws and shadow casters are ready.
For source draws currently covered by an authoritative regional cut, the main
view accepts the cut's color readiness alongside the ordinary backing and
independent shadow checks.

Editor pose edits keep authored page membership and picking ordinals stable.
The worker reuses the live draw layout for moves within a forest leaf. Moving
a forest placement across a 128 m leaf boundary rebuilds the affected authored
page's render batches so each stock draw fits one canonical leaf. Publication
checks both the current page revision and the incumbent draw root before
replacing that page's draw set.

- [authored.rs](authored.rs) builds the page catalog from effective authored
  placement records.
- [coverage.rs](coverage.rs) indexes page bounds and selects a conservative
  view and receiver set. An off-camera caster remains eligible when its light
  ray can reach the receiver volume.
- [shadow_visibility.rs](shadow_visibility.rs) publishes page caster
  visibility for directional and local shadow lanes.
