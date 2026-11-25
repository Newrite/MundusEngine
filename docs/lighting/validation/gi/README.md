# RTGI validation

These runners compare main-eye native scene-linear HDR against muted or withdrawn controls. They require Vulkan ray queries, GPU timestamps and a release viewer built for DLAA. Run from the workspace root on a free adapter, with a new output path. See each runbook for its input packs, exact receiver selection and dependencies.

| Check | Runbook |
| --- | --- |
| Opaque off-screen donor, gain controls and scheduler | [Wall](WALL.md) |
| Paged rigid masked material closure | [Alpha](ALPHA.md) |
| Conservative withdrawn bounds for unsupported skin | [Skin](SKIN.md) |
| Current deformed opaque draws and pose withdrawal | [Deformed skin](DEFORMED_SKIN.md) |
| Authored spotlight incident light with separate blocker and shaft controls | [Local spot](LOCAL_SPOT.md) |

## Coastal receiver

Run the held 3440×1440 fixture with the three pinned packs. The script verifies the active indexes from the local data root and records executable, DLL and config hashes.

```powershell
pwsh -File docs/lighting/validation/gi/capture_hdr.ps1 -Viewer $Viewer -DataRoot $DataRoot -OutputDirectory $OutputDirectory
```

The muted/normal/normal/muted arms hold the same ray field configuration and visibility. Muting changes rendered probe intensity. Match completed lit trace, publication, same-eye raster binding and actual HDR/depth for a currently supported inside pixel and unrelated outside control. The reducer validates matching jitter phases and expects a measurable positive receiver channel without a changed outside pixel. Report the magnitude and rejected samples. A stored receiver anchor can outlive its actual unoccluded visibility. Contemporary visibility needs a newly matched physical depth and HDR pair.

## Editor ownership and latency

```powershell
pwsh -File docs/lighting/validation/gi/capture_editor.ps1 -Viewer $Viewer -OutputDirectory $OutputDirectory
pwsh -File docs/lighting/validation/gi/capture_editor.ps1 -Cut -Viewer $Viewer -OutputDirectory $NewCutDirectory
```

The ordinary editor source follows streamed effective placements, current terrain geometry and room identity. Unsupported editor draws contribute unknown bounds. A pending or failed terrain edit keeps the old field withdrawn until the terrain commit. Ownership changes revoke in-flight results. The physical texture cannot be read through a stale bind or while a writer owns it.

The editor optical route moves a donor out of the field, undoes, redoes and saves. It reopens the saved layer in a new editor. The cut variant also enters a distinct second space with the opposite signed lobe and then returns. The reducer checks withdrawal, current geometry and source, prepared binding, inside/outside colors, same-phase stability and time from mutation through first useful/stable readback. The tests use two normal arms and eight distinct jitter phases. Native readback completion bounds visible update latency from above.

Measure ordinary timings separately with optical readback disabled. Include actual BLAS/TLAS work, copies, trace, retire and resolve with shared acceleration cost charged once. A valid atlas boundary establishes eligibility. Normal-dependent interpolation, occlusion and material determine the actual visible response. See [lighting acceptance](../../acceptance.md#required-receiver-behavior).
