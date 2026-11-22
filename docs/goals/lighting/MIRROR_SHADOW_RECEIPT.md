# Reflected directional shadow draw receipt

On the standing Coastal Vulkan route at 3440x1440 (70ae2d0), 281 queue-confirmed donor-bounds frames had p95 mirror shadow cost 5.759 ms. The individual C2 and C3 p95 values were 0.670 and 5.020 ms. Subtracting those two scopes within each frame leaves a p95 mirror envelope of 0.399 ms. This arithmetic excludes any scheduling, cache allocation, copy, or rebind cost. The underlying captures are in `artifacts/lighting/reflections/donor-bounds-ab/261123-054749-909-70ae2d0`.

## Observe an actual stock pass

An optional render-world `ShadowLayerDrawProbe` requests one exact direct C2/C3 `ShadowOverlayView`. The stock pass checks camera, light, cascade, generation, matrix, attachment, layer and biases through the existing producer identity. It uses its normal draw functions and order. The receipt reports the depth load operation, effective raster rectangle, actual tracked direct and indirect command counts, and item outcomes. A tuple may skip or succeed without issuing a draw. Raw access makes an item's physical command count unknown. The encoder publishes the receipt once its own submission completes. Each request uses constant-size storage.

Run the existing Vulkan headless water example in a fresh output directory:

```powershell
cargo run --release -p mundus-viewer --example water-reflection -- artifacts/lighting/reflections/draw-receipt-01 --shadow-draw-receipt
```

The fixture keeps its lit and occluded offscreen donor and second-camera pixel controls. On the unscissored occluded reference it queues the ordinary caster for the distant cascades and instruments one of those layers. Two temporary non-mesh items exercise a skipped tuple and a successful no-op alongside directly issued stock draws. The run must print the matching submitted receipt and exit successfully. Adding `--donor-bounds` also runs the four existing donor-bounds cases.

## Required before any cross-frame reuse

The stock directional depth array reuses the same physical layer for other eyes. A completed prior draw cannot grant future sampling rights. Reuse needs private depth residency with its producing submission and consumer lifetime, or an explicit lease suppressing every conflicting stock writer until consumption. A pair of private 2048-square D32 layers alone occupies 32 MiB.

A reusable layer also needs an incrementally maintained content generation from the owners of all depth inputs. It must cover caster membership and visibility, draw readiness, effective mesh and LOD ranges, instance transforms and grouping, alpha texture contents and cutoff, animated deformation, and material/pipeline depth state. Include source space, light, cascade projection, raster footprint and bias in the comparison. A change or unsupported producer must revoke the generation before sampling. Stable pipeline or buffer IDs can outlive in-place writes. This leaf records a single submitted pass and keeps cross-frame caching disabled.
