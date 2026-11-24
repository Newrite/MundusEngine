# Directional forest HLOD

`exterior_shadows.forest_hlod` enables the ordinary forest runtime for direct
C2 and C3 shadows of the selected room sun. `max_source_draws` bounds the
number of original draws examined per physical cascade per frame. The main
and reciprocal planar cameras each use the current directional caster prism
and their own distance-band history. The caster prism omits the near plane
as stock directional culling does, including sunward casters outside the
color view. The planar shadow selection uses the reciprocal camera recipe
independently of its color forest setting.

Discovery uses the authored 128, 256, 512 and 1024 metre hierarchy. The first
half of the shared node request grant goes to the color eyes when they can
use it. Directional and remaining color demand share the rest. All consumers
reuse the same slab source proofs, mesh and material residency, model
allocations, and installation budgets. An oversized group remains available
through its smaller authored branches and through the ordinary renderer.

The direct pass qualifies all required material groups in a spatial cut. It compares
canonical placement row coverage, tests the current prepared stock items,
and requires lower indexed work and fewer physical commands. Masked groups
require the stock StandardMaterial alpha program, matching cutoff, and
the currently bound resident texture view and sampler. The proxy draws
read the shared model allocations. The renderer retains the
current prepared stock phase, so pending geometry, a mismatched caster
identity, unsupported draw layouts, and revoked proofs use stock in the same
frame. Queued exact atlas draws own their covered rows first. The forest path
can only replace complete groups still present in the original phase. An
exact atlas may own a complete material group within the cut. Every remaining
material group must qualify for the cut to issue or advance its distance-band
history. A pending successor keeps its still-current incumbent available.
Current primary C3 receiver refinement keeps ownership of that physical view.

Debug logs include discovery visits by eye, sun and cascade, selection and
qualification time, source draws checked and omitted, and proxy commands
and index references. The pass command census reports the issued total,
the exact seed command and the stock-equivalent residual. These counters measure
work reduction in encoding and rasterization.

`visibility_replay` optionally reuses positive stock visibility for physically
drawn groups. It tests an enclosing world-space box once per chosen cascade.
Unchanged member bounds in a fully enclosed group skip ordinary per-caster
intersection tests. A changed caster or a grazing scope runs the current
stock test. All original IDs remain available to extraction and the stock
phase so a withdrawn geometry group can restore the same frame.

Directional extraction can also retain a cascade's complete collected stock
visibility when every current main/render entity pair is identical. This
avoids rebuilding the extracted list and sorting, diffing and copying it before
specialization and queueing. A change uses the current complete pair list and
ordinary collection in the same frame. Trace the `retained_pairs` count with its
physical view and frame to attribute avoided collection work. Current render
entity lookups, specialization invalidation and phase readiness still run.

Native qualification should compare the same pack and route with this field
present and absent. Join each physical cascade to its held and moving depth
images, command counts, and scope and preparation timings. Include a low-sun
view, a reciprocal capture change, eviction, and an exact-atlas overlap.
