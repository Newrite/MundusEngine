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

A packed Game page may publish ordinary residual draws under its page root
while an authenticated regional acquisition prepares. The v1 packed body is
still read and validated in full. The worker uses canonical donor membership
to omit donor indexing, batch preparation, and rendering resources. Planned
coverage leads admission while work progresses. A current renderer grant
authorizes readiness for the omitted section.

When independent demand or a failed regional acquisition needs stock again,
the same page owner prepares a donor-only section beneath the residual root.
The old regional packet can hold the new draws out of main color while their
mesh, material, model rows, and independent shadow passes prepare. A guarded
routing successor adopts those draws with the same canonical coverage. The
residual root and draw entities stay live throughout. Independent shadow,
secondary view, Editor, and ray requirements can still require stock work.
Pressure can retire a ready supplemental donor without moving the residual
when the current cut covers the omitted cohort and ordinary demand permits it.
The first validated read can keep only the omitted donor records under the
shared optional host budget. Recovery reuses them for the same packed source,
room generation, shard revision, residual root, and donor membership, and
prepares only the required donor draws. The retained records can outlive a
donor draw retirement. Host pressure can discard them independently. A miss
returns to the ordinary authenticated read and can retain the records again
if the shared budget admits them.

Editor pose edits keep authored page membership and picking ordinals stable.
The worker reuses the live draw layout for moves within a forest leaf. Moving
a forest placement across a 128 m leaf boundary rebuilds the affected authored
page's render batches so each stock draw fits one canonical leaf. Publication
checks both the current page revision and the incumbent draw root before
replacing that page's draw set.
Editor draw tags use scene ordinals even when the draw contains page-local
members. Admission, retirement, and pose publication advance the room's
authored page epoch so an earlier viewport readback cannot select a stale
placement.

- [authored.rs](authored.rs) builds the page catalog from effective authored
  placement records.
- [coverage.rs](coverage.rs) indexes page bounds and selects a conservative
  view and receiver set. An off-camera caster remains eligible when its light
  ray can reach the receiver volume.
- [retained.rs](retained.rs) keeps optional decoded donor records and releases
  their shared host reservation under pressure.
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

For packed tickets, `read_payload`, `payload_bytes`, and `source_rows` report
completed reads and decoded rows. Reused donor input reports
`avoided_payload_bytes`, `avoided_decode_rows`, and `reused_donor_rows`.
Retained-record publication and reclamation receipts carry the host lease
bytes separately from model rows and GPU resource requests.

A regional-only coverage episode records a page geometrically considered by
main or attempted color that dropped out of every stock admission lane.
The receipt gives its residency at the episode boundary. Use the same page
address to check for an outstanding ticket, a cancellation or later demand.
