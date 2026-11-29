# Live forest cuts

[runtime.rs](../runtime.rs) combines model and source-range proofs for one eye. The shared model bank supplies geometry across consumers. The main eye, mirror, and each directional group independently own their coverage selection and submission receipts.

The main eye can replace 256, 512 and 1024 m forest regions with one indexed
opaque model row per ready regional mesh. Distance policy selects the desired
frontier. A ready ancestor can cover a pending finer branch while the finer
request continues. Packed placement authority certifies the product's canonical
donor runs and reconciles whole draws for whichever stock pages have published.
An unpublished page contributes logical coverage with no render entities. When
its stock roster changes, a successor can reuse the same verified alias backing.
Packed and strict stock proofs share the source preparation allowance. Stock
classification is resumable by published shard. A completed proof is shared
across regional candidates while its canonical slab and page roots are current.
Installed rosters get renewal priority when their physical stock changes. The
renderer can withdraw stale physical coverage while a new roster is pending.
Initial color readiness checks the admitted plan's authenticated shard roster
against live placement demand. A shard outside the main color demand can block
a regional replacement. Startup excludes that replacement as soon as the
current page state establishes the blocker. In-view stock coverage and
independent shadow submissions still require their own render checks.
During startup, a new primary cut selects proxy branches whose source slabs
are admitted in the current window. A cached model can stay resident while
the selector uses ordinary stock for that branch.

The renderer grants coverage after checking the current mesh slices, model
storage, deferred material and pipeline. It records physical submission
separately. Leaving the frustum culls the alias while a valid cut can keep its
spatial ownership and allocation. A withdrawn binding restores ordinary view
visibility. Intentional switches that still need stock request it before
releasing a ready regional cut.

The selected distance band keeps its hysteresis through transient renderer
revalidation. A prepared regional draw can refresh unchanged material and
mesh data after shared GPU storage is rebuilt, preserving coverage in that frame.
The game driver reuses canonical root rosters across the same authenticated
tier publications. A stationary main eye can replay a settled frontier's
requests when no drawable candidate awaits preparation. Backing and packet
withdrawal still run through the live ownership and extraction checks.
The model bank republishes upper geometry demand when model membership,
the directional lead, or its staging progress changes. A new geometry
catalogue or another writer's publication also invalidates the snapshot.
Pending eye cuts retain their ordinary model owners through source proof and
render publication. A model that loses all consumers can keep its staged rows
on the existing shared allocation. The renderer removes dormant storage from
active preparation and draw lookup. Reactivation rechecks the authenticated
layout and current mesh before normal renderer preparation validates the
binding. The model bank reclaims dormant allocations under the shared GPU
and host pressure signals, including denied live admission. A backing revision
invalidates affected standby rows without walking the bank in stable frames.
Retirements use the existing queue fence.
Ordinary directional selection can reuse a settled frontier across identical
windows and views while its source, backing and submission receipts are current.
Ready groups used to evaluate a frontier remain available until the selection
drops those inputs. This preserves the result when a group is valid but another
representation wins. Pending groups wake the retained decision on a real
source, placement, model readiness, or mesh backing change.
The engine's existing cascade caster list can reject a whole-group offer
before it recalls dormant storage. A missing source is a witness for that
group and cascade, and the full group is tested again when the source returns.
An applied independent regional canopy leaves ordinary directional offers
eligible only in non-overlapping branches of the same root.
The [directional comparison receipt](directional/README.md) retains a completed
result while its receiver, coverage and draw inputs stay current. Directional
cuts keep the shared source proofs they already use across preparation steps.
Main discovery preserves an active wave while its source or model preparation
advances. A stalled request returns on a relevant input change or recovery of
the denied reservation. Work displaced by a directional wave can resume when
that shared lane has finished.
The next finer tier's exit distance limits coarse fallback on approach.
Refinement requests ordinary stock while the incumbent still covers the view.
An excessively coarse visible incumbent can release to ready stock while a
finer regional candidate is pending, including between discovery windows.
An independently ready subtree can change tier while an unresolved sibling
retains its current coverage. The renderer stages an authoritative successor
while the incumbent emits. For a change in canonical coverage, whole stock
draws witness the exact rows released to and absorbed from stock. Released
draws prepare their ordinary phases under the incumbent. The guard rechecks
current intent and backing, then updates the changed aliases and stock routing.
Shared aliases and untouched ordinary draws carry through the transfer. The
application adopts the renderer receipt before the next demand update. An
unverified transition uses the ordinary stock handover.
Only main-eye deferred color and its represented prepass phases participate in
the compact cut. Shadow and reflection views keep their own eligibility.
The regional color selector uses each level's explicit entry and exit
distances. The viewer can override them independently of the per-tree
spatial bands. A desired canopy has priority on its branch while a live
preparation lead makes progress. The renderer can keep the current
coverage or use ordinary stock while its replacement prepares. These
fallbacks never set the desired frontier's hysteresis.
[Viewer configuration](../../../../../config/README.md#main-view-forest-lod)

A grazing per-tree incumbent can hand off to a ready per-tree cut with
the identical stock roster. The renderer stages the successor beside the
incumbent, verifies the submitted canonical coverage and both deferred
phases at the same raster, and then swaps alias ownership. Shared aliases
and the current stock watch carry through. A swap acknowledgement
changes the installed packet; the ordinary physical draw receipt
establishes the applied frontier.

- [driver.rs](driver.rs) attaches current roots, manages eye owners, and joins game-world selection with render-world submission.
- [canonical.rs](canonical.rs) assigns stable canonical slab row addresses for a complete current root.
- [source.rs](source.rs) derives whole-slab stock ranges for source coverage and cut recovery.
- [models.rs](models.rs) owns shared resident forest model allocations and checks prepared draw viability.
- [promotion.rs](promotion.rs) stages wider cuts while incumbent and new stock coverage remain drawable.
- [projection.rs](projection.rs) projects guarded main-eye coverage into ordinary streaming residuals when stock recovery is available.
- [mirror.rs](mirror.rs) applies scoped reflected choices and optics checks to the linked water mirror.
- [directional.rs](directional.rs) selects whole caster groups per directional recipient. [Directional consumers](directional/README.md).
- [cpu_receipt.rs](cpu_receipt.rs) observes CPU culling and rendering work for admitted cuts.
- [grazing.rs](grazing.rs) runs a brief stock comparison for a complete grazing color cut.

The Game and Editor nominate the same cut over checked tier plans. Editor
lookups authenticate the editable rows by stable ID, current pose and exact
physical batch ownership. A product remains eligible only while the current
source sequence and its mesh backing are live. View demand can change while a
valid mesh stays resident. [Regional product ownership](../../forest_tier_startup/README.md)
