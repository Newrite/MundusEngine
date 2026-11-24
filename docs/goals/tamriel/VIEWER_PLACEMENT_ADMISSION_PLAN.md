# Viewer Placement Admission

Activate the placement-page derivative when a cooked room has its index. Read only the checked index and cooked environment during room admission. A room whose derivative is present reports derivative errors through the existing primary/portal failure policy. Legacy cooked rooms without a page index use one room draw set.

Ordinary raster editing uses the same page cut with live rows from the admitted authoring scene. The editor keeps one complete CPU source for terrain, selection, history and save. Page workers copy only the admitted rows. Published page-local draw ordinals map to the stable authored ordinals, and a delayed depth pick checks the exact page owner. Live pose edits refit affected page bounds and update existing groups in place. The cooked HLOD cache verifies its source independently. Authored ray diagnostics still use their full-scene manifest, while packed shadow and ray proofs require their cooked page authority.

Use the exact VFS mounted by the viewer and share its pinned placement source across a bounded I/O worker. Prepare the candidate page with the existing placement index, skin estimates and static batch planner. Reuse draw construction, resource binding and Render acknowledgement for each page. A room owns its environment, portal layer and page draw sets. Page completions carry the room root generation, and admission or cancellation never replaces the room origin.

Derive the conservative color coverage from actual perspective far distance, aspect and FOV. Use the full catalog for caster demand while the room can render directional shadows, until tighter caster coverage is proved. Rank pending required pages by distance to the actual main or mapped portal eye. Post the attempted movement and traversal eyes before checking coverage. Admit monotonically during one room residency. Release the entire cut on room exit and retain the prior GPU ownership checks for skinned draws.

Admit independent page draw sets through the viewer's normal asset and ECS path. The optional viewer JSON settings `placement_page_jobs`, `placement_page_read_bytes` and `placement_page_apply_budget_us` default to eight admitted I/O tasks, 4 MiB of combined worker and ready logical payload bytes, and 500 µs of elapsed application per update. The I/O pool controls actual CPU thread count. One oversized payload may use the transient queue alone. An indivisible page may overrun the apply allowance, and subsequent updates repay the elapsed time before another publication. GPU preparation remains a separate acknowledgement.

The initial authored main-view cut stages a ranked prefix across the available compute workers. Workers can prepare several pages per task while each page retains its own byte reservation and revision check. The input byte ceiling still covers staged and completed pages. The configured elapsed allowance bounds both snapshot staging and application, with separate carry for each phase. Ordinary motion and packed reads keep individual page tasks.

Dispatch ranks at most the room's descriptor count when a worker slot and payload bytes are available. It exits immediately once all descriptors have residents. `covered_at` is called by movement, portal and readiness checks. A finite cut can scan the descriptor count on each such call. The all-caster cut first checks resident count and then walks ready states, without a descriptor lookup per page. These bounds apply to the 1,480-page Coastal Continental pack.

Static batching consumes the single existing GPU byte allowance across resident draw sets and all prepared and outstanding work. Each task reserves up to its page's instance size before dispatch, and the reservation shrinks to the actual planned instance bytes when it prepares. Actual deferred application transfers the charge to its resident draw set. If the allowance runs out, the same batch planner emits direct draws for remaining placements. Skin palette bytes include all resident page draws and any retiring skin registrations.

Prove actual near admission in a headless Bevy app with the full cooked scene absent, a visible near placement and one far outside the camera envelope. Step movement demand outward and finish a stale in-flight request after abandonment to verify cancellation and root ownership. Preserve editor and full-room tests. A finite fixture covers the selector and residency contracts. Native exterior coverage and full frame-time measurements have separate acceptance.

RTGI workers can clone the immutable source from `Stream::placement_page_source`. Key geometry ownership by space, page and the returned room generation. Use the page digest to identify row bytes, while a new snapshot or asset revision gets independent geometry ownership. Extract consumes published RTGI geometry instead of opening VFS files.

## Headless verification

The viewer test cooked a loose four-page fixture and omitted its legacy scene resource. The actual `stream_spaces` system submitted both near reads in one update, then published only the near placements for the active eye. The test substituted Render acknowledgement after observing that publication alone left the room unready. An attempted move admitted a far page while preserving the near draws and room root. Retiring the room during a fourth read discarded its stale result and removed its root and placement entities. A worker test also leaves an earlier task pending and confirms the later result can complete and release its reservation independently.

The locked offline viewer suite passed 207 tests with one pre-existing measurement ignored. Formatting and strict Clippy passed for viewer bins and tests. All-target Clippy separately reported the existing eight-argument Raster Irradiance example system.

Native exterior coverage, terrain and placement readiness together, actual deferred and Render stage timing, and the allocation high-water mark over traversal remain to be measured. A shadow-casting Coastal room demands all its placement pages for complete readiness under this policy.

## Coastal startup follow-up

The 3a6427d release acknowledged 734 of 1,480 required pages before the 30-second spawn guard expired at 3440 × 1440. Repeating that paged launch with a malformed legacy scene override acknowledged 735 pages and reached the same guard. The paired legacy launch reached terrain-settled capture. The original scheduler submitted one page in one update and published it on a later update, imposing at least 2,960 updates in the conservative all-caster case. Paged room metadata published in 36.8 ms, while the median page request-to-publication interval was 20.463 ms, including update boundaries.

- Bound concurrent readers independently from the frame apply budget. Keep a single logical payload-byte allowance across reads and completed-but-unpublished pages. An indivisible page larger than that allowance may proceed alone.
- Reserve static instance bytes from the existing global allowance before each dispatch. Charge prepared pages by their actual planned static bytes and transfer the charge to their resident draw sets during deferred application.
- When a worker finishes, make its page available independently of earlier jobs. Compare the room root generation before accepting the result and again before publication. Cancel or release abandoned work and leave confirmed draw ownership intact.
- Apply the ready queue under the measured elapsed ECS allowance. A whole page may overrun it, and subsequent updates repay the overrun. Track worker read and validation, placement preparation and actual ECS apply separately.
- Keep required caster coverage and test the same native startup and first-turn route. The earlier sample is available in `artifacts/coastal-highlands/paged-native/3a6427d`.

## Coastal publication pacing follow-up

A pose-specific color and four-cascade caster probe at Coastal's 18 km view distance needed 1,395 of 1,480 pages at the fixed flight start. The monotonic union reached the full catalog at the first turn. Keep the conservative all-caster cut until there is a view-transition contract with meaningful savings.

The elapsed publication allowance now pays carry exactly. An overrun of 41 µs leaves 459 µs for the next Update under the 500 µs default. Updates with no remaining allowance defer publication. Page reads and Render acknowledgement keep their existing budgets and ownership.

With frozen release `29dfe02` on RTX 4070 Vulkan at 3440 × 1440, a single-config A/B changed only `placement_page_apply_budget_us` from 500 to 3000. Room metadata publication to complete GPU acknowledgement fell from 22.295 s to 7.435 s, with all 1,480 pages confirmed in both runs. Both settled screenshots had zero pixels that differed by more than eight levels in any RGB channel. These runs measured the existing configuration knob on the old release. The exact carry fix is verified separately. Raw evidence is in `artifacts/coastal-highlands/view-placement-demand/933c08c`.
