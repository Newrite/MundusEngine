# Prepared masked shadow receipt

Set `MUNDUS_C3_MASK_RECEIPTS` to a new file path alongside `MUNDUS_C3_DEPTH_PROBE` and `MUNDUS_C3_VALLEY_STILL_PNG`. The existing standing Coastal route hold publishes the texture and mesh receipts during extraction. The render observer reads the same prepared C3 phase after LOD selection and paired-card preparation. It records the total matched draws and one representative for each selected mesh, pipeline, material and texture slot.

Each record joins the stock material bind group and slot, mask cutoff, bound image and default trilinear sampler to the stream's acknowledged RGBA8 sRGB mip window and byte digest. The window covers the full physical image view. Geometry comes from the stock draw's own LOD and paired-card resolution, including cull and front-face state, depth-clamp mode, vertex and UV layout, physical index and model ranges, and the corresponding streamed mesh tier and VFS byte span. Paired records include the digest of the index array supplied by the mesh owner. Unsupported commands, missing or out-of-date allocations, nonzero mip bias and unsupported material or sampler settings produce no receipt.

## Native depth comparison

Set `MUNDUS_C3_MASK_D32` to a fresh output path on the same Coastal standing capture with the cooked arena enabled. The observer writes separate `spruce.json` and `oak.json` extensions. Repeat with `MUNDUS_C3_MASK_D32_FIVE_DEGREES=1` and a fresh output path. In that run the fixture sets the exterior sun elevation to 5° and preserves the authored azimuth. The report records the actual light direction and C3 matrix. Use separate evidence runs for timing.

The original largest-group selection at `864d3be` produced stock A/A and packed equality at both angles without qualifying either mask. Coast spruce wrote no stock depth and its opaque draw covered 47 texels at the authored angle and 75 at 5°. Paired oak wrote 200 and 100 texels respectively, with zero alpha holes. The terminal mip control changed zero words in all four reports. Oak's first-triangle control changed 200 and 98 words. The biggest group by instance count did not measure mixed alpha at the C3 texel footprint. [Authored reports](../../../artifacts/lighting/integration-base/release-864d3be09d924a7022fe1cf86291e7d299fdf485/masked-d32/authored) · [5° reports](../../../artifacts/lighting/integration-base/release-864d3be09d924a7022fe1cf86291e7d299fdf485/masked-d32/five-degrees)

The first eligible prepared stock item fixes each family's profile. The fixture selects up to 16 ready groups from distinct cooked pages and at most 512 instances in descending group size with page and ordinal ties. Every group shares the effective physical mesh and index range, pipeline, cutoff and bound mip tail. Selection completes before any D32 data exists. The report records the chosen page ordinals, ordered poses and binding receipts. The stock arms replay the selected tuples in phase order.

The fixture joins the ordered poses and current page leases to the shared caster arena. The arena's cancellable I/O task prepares two requested LOD1 variants, conventional spruce and paired oak, from the same validated VFS source as its base meshes. The existing paired-card certifier generates the alternate index sequence. Each selected variant uses the arena's ordinary shader vertex and index buffers and its normal upload and retirement path. The default mesh and alpha uploads get budget first. Additional variant buffers are limited to 8 MiB within the existing GPU allocation budget, and mip digests use the remaining CPU packet budget. The report gives the physical buffer and texture identities. Missing or unmatched data refuses the replay.

The packed draw borrows the selected resident mesh through the same arena lookup as the tile producer. It samples a view of the complete alpha allocation after the requested mip window and resident digest match the physically verified TextureStream tail. This join performs no VFS read or new texture or mesh upload in the render turn. It checks the actual LOD and facing and cull state, with the published paired digest matched to the stock indices. The native opaque control replays the same stock tuples with only their selected physical fragment stage removed. All stock arms must issue the same ordered direct geometry. The full stock viewport and D32 format are used for all six readbacks, with the existing byte cap.

Stock qualification requires exact stock A/A, written depth, clear holes inside the opaque footprint and zero stock coverage outside that footprint. Packed acceptance also requires zero raw word differences, a coverage change from the terminal mip and a signed first-triangle difference. A terminal 1×1 texture supplies constant alpha. On a genuinely mixed footprint it therefore takes away surviving coverage or fills holes. An unqualified bounded selection stays unqualified regardless of the packed result. The packed shader still uses row dot products and implicit sampling, so a qualified selection can expose a physical difference even with matched inputs. Atlas partition eligibility still depends on full optical and receiver evidence. Stale lease, alias and mismatched paired cull need separate counterfactual evidence.

## Atlas handoff

The retained-resolver Coastal A/B/B/A increased median attempted C3 draws from about 1,000–1,128 to 6,586–6,590 with the same 33,551-draw residual. Across all runs the queue confirmed 1,635 discards, with 12 attempts pending and no armed selections. Ordinary C2/C3 remained 18.4–19.0 ms at p95. A resident variant is one input to a smaller residual. It does not certify a tile. [Matched A/B/B/A](../../../artifacts/lighting/integration-base/release-9dbeb4a1ca30d6ea7caba163b45537b560763a61/retained-resolve-ab/cohort-comparison.json)

The current atlas still rasterizes one LOD0/M0 profile. A future C2/C3 profile must select its eligible mesh tier, winding, cutoff and alpha window before dispatch planning so the indirect index count and encoded buffer stay paired. Bind the profile to source and tile generations and invalidate when an intersecting page or required quality profile changes. Include the full up-sun domain and validate every required Hardware2x2 receiver tap. The separate views used by mirrors and the directional array read by volumetric fog still require their own covered inputs. Preserve the complete stock cascade whenever a dependent consumer or a current retained submission lacks proof. Count any required stock materialization and receiver fallback in the GPU budget.

## Stock-only Coastal spruce control

The 5800 m Coastal C3 runs used a resident M2 tail for both crowns. At the terminal levels the spruce alpha bytes are 110–113 and 111, and the oak values are 120–123 and 121. Those levels lie on opposite sides of the authored 0.45 cutoff. A physically resident M2 texture can still sample those levels under minification.

The diagnostic hold clamps the camera and C3 far distance to 1200 m. It keeps the authored sun, the west-facing Valley pose `[10016, 250, 5152]`, and the 2048² stock C3 viewport. The C3 texel is about 1.257 m. The 2.0-texel shadow LOD allowance preserves the expected spruce LOD1. The two cooked spruce groups start at ordinals 46 and 6 in pages `[35, 19]` and `[36, 21]`, shard 0. Their page digests and all 62 ordered ordinals are fixed before replay. This footprint qualifies the selected diagnostic profile. The ordinary 5800 m profile keeps its own evidence.

From the workspace, set `$binaryPin` to the exact combined release's `binary.json` and `$evidence` to a fresh absolute artifact directory. Use an idle native GPU.

```powershell
$optical = 'artifacts/lighting/shadows/optical-c2c3'
$binary = Get-Content -Raw -LiteralPath $binaryPin | ConvertFrom-Json
& "$optical/run.ps1" -Case A1 -BinaryPin $binaryPin -SourceCommit $binary.source -CheckOnly
$inputs = Get-Content -Raw -LiteralPath "$optical/inputs.json" | ConvertFrom-Json
$fixed = Get-Content -Raw -LiteralPath $inputs.inherited_inputs.path | ConvertFrom-Json
$config = Get-Content -Raw -LiteralPath "$optical/stock.json" | ConvertFrom-Json -AsHashtable
$config.camera_far_meters = 1200.0
$config.static_shadow_lod.max_error_texels = 2.0
$config.static_shadow_lod.Remove('cooked_upload')
$configPath = "$evidence-config.json"
$config | ConvertTo-Json -Depth 30 | Set-Content -Encoding utf8NoBOM -LiteralPath $configPath
$env:WGPU_BACKEND = 'vulkan'
$env:MUNDUS_ROUTE_TRACY = '0'
$env:MUNDUS_STATIC_SUN_OPTICAL_HOLD_SECONDS = '36'
$env:MUNDUS_C3_DEPTH_PROBE = "$evidence/c3-depth.f32"
$env:MUNDUS_C3_VALLEY_STILL_PNG = "$evidence/still.png"
$env:MUNDUS_C3_MASK_D32 = "$evidence/masked"
$env:MUNDUS_C3_MASK_D32_STOCK_ONLY = '1'
& $fixed.harness -Mount $fixed.mounts[0].mount `
    -AdditionalPackedMount @($fixed.mounts[1].mount, $fixed.mounts[2].mount) `
    -Backend pack -SourceCommit $binary.source -Config $configPath -Profile valley-still `
    -Pitch -4 -Altitude 250 -TimeoutSeconds 160 -Viewer $binary.viewer.path -Evidence $evidence
$report = Get-Content -Raw -LiteralPath "$evidence/masked.spruce-stock.json" | ConvertFrom-Json
if (!$report.accepted) { throw 'Stock spruce D32 control did not qualify' }
```

The report identifies the physical bindings, mesh range, placement transforms, mip tail, sampler, projection and per-plane BLAKE3 digests. Each replay emits a tight row-major little-endian D32 plane. Qualification requires byte-identical stock A/A, both writes and holes inside opaque coverage, zero all-discard writes, and removal of written depth when the second group is omitted. The one-group control must preserve every surviving depth word.

## Masked stock C3 replacement pilot

`static_shadow_lod.masked_replacement` selects one closed masked cohort for the physical C3 replacement path. The profile specifies a proven regular indexed mesh tier, cooked page digests and exact ordered draw groups, alpha texture, mip-tail digest, cutoff and stock projection. The producer rasterizes the selected tier and mip view into the existing tiles. The stock pass seeds those completed tiles and draws the current residual. The admission checks the same prepared mesh, material, sampler, UV0 and mip-tail binding before skipping any draw. A missing or changed page, mesh, image, pose or stock profile falls back to the ordinary C3 pass.

Generate the pilot B configuration from the accepted stock control and the existing opaque replacement budgets. The stock control's viewer config is the A configuration. Use the qualified profile's unchanged standing route and packs. Replace `$replacementPath` with a fresh output file.

```powershell
$runs = 'F:/MundusEngine/artifacts/lighting/recovery'
$control = Join-Path $runs 'coastal-spruce-stock-a530712'
$receipt = Get-Content -Raw -LiteralPath "$control/masked.spruce-stock.json" | ConvertFrom-Json -AsHashtable
if (!$receipt.accepted) { throw 'A qualified stock receipt is required' }
$proof = $receipt.inputs
if ($proof.stock_cascade -notmatch 'depth_bias: (\d+), normal_bias: (\d+)') { throw 'Bias receipt missing' }
$depthBias = [uint32] $Matches[1]
$normalBias = [uint32] $Matches[2]
$config = Get-Content -Raw -LiteralPath "$control/viewer-config.json" | ConvertFrom-Json -AsHashtable
$opaque = Get-Content -Raw -LiteralPath "$runs/coastal-opaque-page-35-19-9b23167-replacement/viewer-config.json" | ConvertFrom-Json -AsHashtable
$upload = $opaque.static_shadow_lod.cooked_upload
$upload.texel_meters = 1.25732421875
$upload.raster.receiver.Remove('replacement_pages')
$config.static_shadow_lod.cooked_upload = $upload
$config.static_shadow_lod.masked_replacement = @{
    mesh_id = $proof.mesh_asset; mesh_level = $proof.mesh_level
    texture_id = $proof.texture_asset; base_mip = $proof.base_mip; mip_digest = $proof.mip_digest
    cutoff = [BitConverter]::UInt32BitsToSingle([uint32] $proof.cutoff_bits)
    stock_size = $proof.size; stock_projection_bits = $proof.clip_from_world_columns_bits
    stock_depth_bias_bits = $depthBias; stock_normal_bias_bits = $normalBias
    groups = @($proof.groups | Sort-Object { $_.page.cell[0] }, { $_.page.cell[1] }, { $_.page.shard } |
        ForEach-Object { @{ page = $_.page; page_digest = $_.page_digest; ordinals = $_.placement_ordinals } })
}
$config | ConvertTo-Json -Depth 30 | Set-Content -Encoding utf8NoBOM -LiteralPath $replacementPath
```

Capture A, B and revoked R with the same release and `MUNDUS_C3_FINAL_DEPTH_PROBE` targeting each arm's `c3-depth.f32`. Explicitly remove `MUNDUS_C3_DEPTH_PROBE`, which installs the stock-only timing probe and disables the replacement hook. Remove `MUNDUS_C3_MASK_D32`, `MUNDUS_C3_MASK_D32_STOCK_ONLY` and `MUNDUS_C3_MASK_D32_FIVE_DEGREES` from all three arms. The stock-only qualification above is a separate capture. Keep `MUNDUS_C3_VALLEY_STILL_PNG` for contemporaneous RGB captures at the standing hold. Set `MUNDUS_STATIC_SUN_OPTICAL_REVOKE=1` for R only.

Log `mundus_viewer::render::shadow_lod::tile_runtime::optics::stock=debug`. A successful B receipt reports the actual stock layer with two excluded draws, 62 instances and 56,544 indices on the seeded stock pass. Compare the physical C3 D32 output and matching RGB crops to A. Report coverage changes and depth discrepancies within the qualified footprint, along with GPU tile, resolve and residual costs. The revoked arm must retain ordinary C3 coverage for both groups. This 1200 m profile provides evidence for the selected cohort and projection.
