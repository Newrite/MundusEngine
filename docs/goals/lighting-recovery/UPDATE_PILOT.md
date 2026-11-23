# Shared GPU update allowance pilot

The viewer can compare fixed, independent shares with an allowance that either ready producer can use. The two producers are the GI probe trace and packed directional shadow tile raster. The experiment requires `ray_irradiance` and cooked shadow raster with `replace_stock_c3`. Omit `lighting_update_budget` to use the existing budgets without the experiment. Existing profiles omit it.

## Configuration

Add the optional `lighting_update_budget` object to a copy of the existing viewer JSON passed through `--config`.

| Field | Meaning |
|---|---|
| `mode` | `split` divides available time evenly. `pooled` lends unused time to ready work. |
| `steady.envelope_us`, `steady.mandatory_reserve_us` | Per-frame experiment envelope and externally measured conservative reservation for the scenario's mandatory GPU work. |
| `bootstrap.envelope_us`, `bootstrap.mandatory_reserve_us` | Separate envelope and mandatory reservation during the startup cohort. Include the legacy fallback and build/upload path in these measurements. |
| `bootstrap_frames` | Number of app frames starting at the first render graph frame. Record work that misses this window. |
| `cold_probe_us` | Positive externally measured reservation for the pilot's first uncalibrated single probe, at or below the local GI ceiling. |

Every numeric field must be positive. For each scenario, pin the same measured reservations and bootstrap window in both modes. A reserve greater than its envelope logs overload and leaves zero headroom. An equal reserve leaves zero headroom. The bootstrap and steady envelopes apply within their respective cohorts. Both modes respect the existing local ceilings. Configure enough headroom for the intended minimum chunks and verify that the scene actually supplies them.

## Admission and receipts

Before the existing GI position, tile preflight polls completed work and checks the next legal chunk for current caster coverage, calibrated cost, available staging memory and device limits. The producer keeps one planned tile dispatch input with its immutable caster arena generation. Within the existing CPU planning allowance it can rotate past candidates whose next chunk exceeds their current share, retaining their queues and cursors. The preview and later tile planning share the tile's CPU elapsed allowance and require time remaining when optional encode begins. Zero headroom skips optional tile planning while completion and withdrawal proceed. Current sun, view, projection and coverage are checked again where used. Same-frame tile admission uses the balance after the actual GI estimate charged at encode. When both minimum chunks fit, the GI grant preserves the tile minimum. When each fits alone, the next frame with contention favors the producer that did not encode. An impossible or unavailable request consumes no share. CPU build/planning, upload bytes, in-flight memory and resident memory retain their own controls.

Zero or insufficient GPU grants leave optional work queued. The GI path consumes a completed timestamp exactly once, even if the next batch waits. Calibrated batches use the existing whole-field and 64-probe timing histories or the most recent per-probe measurement with headroom and a single-probe overhead floor. A trace awaiting its first current sample can send one probe at `cold_probe_us` when a historical block fails to fit. An invalid or missing timing pair, an actual single-probe overrun, or a calibrated minimum above the local safety ceiling fails that GI generation through the existing fallback. Tile cost recovery and permanent rejection also use the local hard ceiling. Timestamp misses or failed publication may discard a result after its GPU cost was incurred. Submitted time is estimated at admission and checked later using separate GPU receipts. The envelope measures this experiment's admission. The full lighting package retains its independent 4.50 ms p95, 6.00 ms p99 and 6.00 ms update-frame criteria from [the lighting budget](../lighting/BUDGETS_RU.md).

## A/B measurement

1. Pin one binary, content record generation, renderer settings, camera path and cache state. Measure the mandatory path for each window using the existing GPU package ledger, including current shading/shadow work, fallback, BLAS/TLAS, atlas initialization and required publication work. Choose conservative scenario reserves from the measured frames and record the source runs.
2. Run matched `split` and `pooled` arms for trace-ready/tile-idle, tile-ready/trace-idle and concurrent readiness. Keep both enabled in every arm. Verify each cohort from the runtime ready rows. Use identical input sequences and independent output directories. An app-frame window spent warming an atlas and a later frame that actually replaces stock work are distinct observations. The current packed producer warms a static atlas for the projected sun, so these runs establish scheduling behavior for its real chunks. Sun-angle mismatch, fallback and dynamic-sun coverage still need their own cases.
3. Join `lighting update frame allowance` and `lighting update frame charges` by `app_frame`. Join `lighting trace ready`, `lighting trace GPU receipt` and `lighting trace bound receiver` by trace generation and frame, using batch as the receipt subkey. Join `lighting tile ready`, `lighting tile GPU receipt` and `lighting tile completion` by atlas generation, tile coordinate and frame. The GPU receipt frame is the encode frame. The completion/bound frame is when publication was observed. Measure first-ready to first-valid publication and verify actual stock replacement using the existing C3 receiver rows. Count incomplete, withdrawn, denied and fallback periods explicitly. Record predicted vs. measured update cost, maximum update-frame package cost, attributable CPU busy and planning/encoding elapsed time, upload work and memory. The existing `profiling.lighting_allocator` route capture supplies memory snapshots.
4. Include an overload run and a contended run where both positive minima fit independently but exceed the shared allowance together. Verify zero optional GPU dispatch in overload, continued completion/withdrawal, and alternating service across eligible contended frames. Report a comparative conclusion only after the matched GPU/package and publication records agree.

Run the focused CPU checks from the workspace.

```powershell
cargo test --locked -p mundus-viewer shared_updates::tests
cargo test --locked -p mundus-viewer trace_budget_
cargo test --locked -p mundus-viewer batch_timestamp_decoding_matches_aggregate_receipt_ticks
cargo test --locked -p mundus-viewer lighting_update_budget_requires_explicit_reserves_and_both_producers
cargo test --locked -p mundus-viewer render::shadow_lod::tile_
```
