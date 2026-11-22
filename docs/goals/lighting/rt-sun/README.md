# Hardware sun receiver pilot

The optional `ray_irradiance.direct_sun` record enables a bounded, centered region of the main eye's native opaque receivers. A reusable scene becomes eligible after the GI producer's TLAS submission completes, while its extracted eye, space, crossing, revision, exact draw pages and drawn sun still agree. Both owners reference the same acceleration structure, instance surfaces, triangle normals and unknown-volume buffer. An epoch change or revoked draw removes permission before the next camera dispatch. Each frame starts with an empty receiver header. An unguarded mesh on the sun's layers, or exhaustion of the CPU allowance for that check, withdraws the entire pilot region.

The first supported domain is an ungrouped, physically confirmed LOD0 rigid page set with one hard directional light, an ordinary reversed-depth prepass and single-sample opaque PBR. The GPU traces toward the receiving pixel from the sunward edge of the certified region. A front-facing opaque blocker proves occlusion. A miss proves clear only when the complete segment reaches the authored room boundary. An intersecting unknown volume, an unsupported surface or light, a changed source, a different depth, or a pixel outside the admitted rectangle selects the regular directional shadow path. Certified segments replace the direct shadow lookup and its screen-space contact multiplier for that light.

Run the packed scene from a build containing this change:

```powershell
& ./docs/goals/lighting/rt-sun/capture.ps1 -Viewer <mundus-viewer.exe> -Cook <mundus-cook.exe> -OutputDirectory <fresh-directory>
```

The fixture derives a dedicated packed room from the existing mesh receiver. Its geometric preflight checks that all eight corners of the actual blocker project above the screen and that the two declared receiver rays respectively intersect and miss it. A deliberately short raster shadow range leaves both receiver pixels fully lit under stock fallback. The route reads the actual main-pass linear HDR and the physical ray results on the same submission. It then adds `NotShadowCaster` to the source placement and requires the next observation from the changed phase to contain an empty RT header and a visibly relit center. The clear control must remain stable. Successful runs create `pixels/receiver.json`; the output also includes the source geometry, config, hashes and viewer/cooker logs.

The fixture admits 1,536 rays with an estimated 0.350 ms cap and 8,192-byte allowance. Compare the GPU `rt_sun_segments` measurement, existing shared AS build and frame p95/p99 against the same scene and camera with the feature disabled. The estimate is an admission input. The existing raster passes remain necessary for other pixels and unsupported classes. General RT Quality requires coverage and cost evidence for additional scene classes and larger footprints.
