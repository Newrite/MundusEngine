# Placement page coverage

[placement_pages.rs](../placement_pages.rs) owns current prepared page draws.
The game and editor share page admission and presentation. Readiness follows
the accepted page identity and its prepared draw owners.
The page queue serves the direct camera's geometry before pages required only
by a secondary view or by shadows. All consumers retain their coverage demand.
After the main room prepares its view, each page leaves pipeline warmup when
its own draws and shadow casters are ready. An off-frustum rigid caster
warms the directional pipeline from its current mesh and material assets.
Its receipt carries the cascade and exact asset identities. Visible casters
still use the ordinary extraction and shadow queue acknowledgements.
For source draws currently covered by an authoritative regional cut, the main
view accepts the cut's color readiness alongside the ordinary backing and
independent shadow checks.

A renderer-granted regional model can satisfy the primary eye before page
reads when the authenticated packet accounts for every authored record in
the packed cell. This uses the existing packet and shard identities. Pages
with unaccounted records, independent shadow or reflected demand, and
pages needed by the editor, same-space portals or ray environment retain
ordinary admission. Withdrawing a grant returns the page to ordinary
demand if the eye still requires it.

In a packed Game room with no portal or ray demand, the visual product owner
can lead stock admission. The placement scheduler gives an admitted, current
regional request up to 250 ms to cover a fully represented cell. The page
still participates in required coverage during this interval. A deadline,
independent demand, or loss of product preparation returns it to ordinary
admission. This uses the existing worker and render owners.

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

## Demand and work receipts

For a targeted diagnostic run of the ordinary viewer, set
`MUNDUS_PLACEMENT_PAGE_RECEIPTS=1` and add
`mundus_viewer::placement_page_receipts=debug` to `RUST_LOG`. Use the same
pack mounts, camera route and quality config in both arms. Run presentation
timing with the receipts disabled.

A room generation and placement page address identify cut changes. A page has
one demand record with a combined reason mask and one ticket per dispatched
attempt. An address may receive a new ticket after cancellation, refresh or
eviction. Count one dispatch or payload record per ticket, including pages
with multiple reasons. Join attached and released pages by the draw root.

| Reason | Mask bit |
| --- | ---: |
| Main color, portal color, mirror color | 0, 1, 2 |
| Directional shadow, local-light shadow | 3, 4 |
| Same five reasons for the attempted pose | 5–9 |
| Proposed sun, pending local light | 10, 11 |
| Full-room requirement, authored refresh | 12, 13 |

Demand describes the placement scheduler's conservative coverage, with main
color removed where currently granted regional coverage satisfies the page.
The ticket joins dispatch, validated packed bytes or authored snapshot use,
CPU-ready work, publication, and rejection. Publication counts render
entities and batched model rows separately and names stock mesh and texture
dependencies for correlation with their own stream traces. A dependency can
already be resident or shared by other pages. Add `mundus_viewer::stream=debug` to
include page GPU readiness by room generation and page address. Resource allocation and physical submission have their own receipts.

A regional-only coverage episode records a page geometrically considered by
main or attempted color that dropped out of every stock admission lane.
The receipt gives its residency at the episode boundary. Use the same page
address to check for an outstanding ticket, a cancellation or later demand.
