//! Cook shared far forest mesh series from effective packed donors.

mod reconcile;
mod silhouette;
#[cfg(test)]
mod tests;

pub use reconcile::{ForestGeometryRepair, reconcile};

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::io::Write;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::{fs, io};

use mundus_vfs::{DeltaPublication, Mount, ResourceFingerprint, Vfs};
use mundus_world::hlod::donors::{
    DonorCoverage, DonorMaterial, DonorResolver, DonorSelection, ResolvedDonor,
};
use mundus_world::hlod::forest_geometry::{
    FOREST_GEOMETRY_VERSION, FOREST_RECIPE_BYTES, FOREST_SOURCE_LOD, ForestGeometryAsset,
    ForestGeometryCoverage, ForestGeometryFingerprint, ForestGeometryLevel, ForestGeometryManifest,
    ForestGeometryRecipe, ForestGeometrySelection, ForestGeometryTexture, forest_distance_bands,
    forest_donor_recipe,
};
use mundus_world::hlod::selection::HlodDistanceBands;
use mundus_world::hlod::{HlodLevel, HlodReadBudget};
use mundus_world::{
    BaseAlpha, MeshAsset, MeshGeometry, MeshVertex, WORLD_INDEX_KEY, WorldIndex,
    WorldRepresentation,
};

use super::vegetation_geometry::OpaqueFarLods;
use super::{LodTarget, Simplifier, compact, lod, write_geometry};
use silhouette::Alpha;

struct RemainingBytes {
    source: u64,
    staged: u64,
}

fn fingerprint(bytes: &[u8]) -> ForestGeometryFingerprint {
    ResourceFingerprint {
        len: bytes.len() as u64,
        digest: *blake3::hash(bytes).as_bytes(),
    }
    .into()
}

pub fn run(args: &[PathBuf]) -> Result<(), Box<dyn Error>> {
    let [destination, recipe_key, inputs @ ..] = args else {
        return Err("usage: mundus-cook forest-lods <new-pack> <recipe-key> <source-pack> [overlay-pack ...]".into());
    };
    if inputs.is_empty() {
        return Err("forest-lods requires a cooked input pack".into());
    }
    let recipe_key = recipe_key
        .to_str()
        .ok_or("forest LOD recipe key must be UTF-8")?;
    let destination =
        crate::hlod::dedicated_output(destination, inputs.iter().map(PathBuf::as_path))?;
    if destination.try_exists()? {
        return Err("forest LOD output pack already exists".into());
    }
    let mounts = inputs
        .iter()
        .map(|path| Mount::packed(path))
        .collect::<io::Result<_>>()?;
    let source = Vfs::new(mounts);
    cook(&source, recipe_key, &destination)
}

pub fn cook(source: &Vfs, recipe_key: &str, destination: &Path) -> Result<(), Box<dyn Error>> {
    if !source.is_packed_snapshot() {
        return Err("forest LOD cook requires immutable packed donors".into());
    }
    let recipe_bytes = bounded_record(source, recipe_key, FOREST_RECIPE_BYTES)?;
    let recipe = ForestGeometryRecipe::decode(&recipe_bytes)?;
    let (bands_body, bands) = forest_distance_bands(source)?.unzip();
    let selections: BTreeMap<_, _> = recipe
        .assets
        .iter()
        .map(|selection| (selection.base.as_str(), selection))
        .collect();
    let world_bytes = bounded_record(source, WORLD_INDEX_KEY, recipe.limits.world_bytes.get())?;
    let world = WorldIndex::from_bytes(&world_bytes)?;
    if world.id != recipe.world || world.representation != WorldRepresentation::Cooked {
        return Err("forest LOD recipe requires the exact cooked world".into());
    }
    let resolver = DonorResolver::new(source, &world);
    let donors = resolver.resolve(
        DonorMaterial::FullSurface,
        forest_donor_recipe(&recipe.profile),
        selections.keys().map(|&base| DonorSelection {
            base,
            mesh_lod: FOREST_SOURCE_LOD,
            texture_first_mip: 0,
        }),
        &mut HlodReadBudget::new(0),
    )?;
    let DonorCoverage::Resolved(donors) = donors else {
        return Err("forest LOD recipe has unsupported effective donors".into());
    };
    let parent = destination
        .parent()
        .ok_or("forest LOD pack needs an output parent")?;
    let stage = tempfile::Builder::new()
        .prefix(".forest-lods-")
        .tempdir_in(parent)?;
    let loose = stage.path().join("loose");
    let namespace = format!("forest-geometry/{}/{}", recipe.world, recipe.profile);
    mundus_vfs::validate_key(&namespace)?;
    let mut remaining = RemainingBytes {
        source: recipe.limits.source_bytes.get(),
        staged: recipe.limits.staged_bytes.get(),
    };
    let mut assets = Vec::new();
    for donor in donors.inputs() {
        let (asset, payload) = build_asset(
            source,
            donor,
            selections[donor.base().id.as_str()],
            &namespace,
            &recipe,
            bands.as_ref(),
            &mut remaining,
        )?;
        asset.validate_receipt(&recipe, selections[donor.base().id.as_str()], donor)?;
        write_staged(&loose, &asset.mesh.key, &payload)?;
        println!(
            "{}: LOD2 {} triangles, derived {:?}",
            asset.base,
            asset.source_triangles,
            asset
                .levels
                .iter()
                .map(|level| level.triangles)
                .collect::<Vec<_>>()
        );
        assets.push(asset);
    }
    let manifest = ForestGeometryManifest {
        version: FOREST_GEOMETRY_VERSION,
        world: recipe.world.clone(),
        profile: recipe.profile.clone(),
        recipe: fingerprint(&recipe_bytes),
        distance_bands: bands_body,
        assets,
        source_payload_bytes: recipe.limits.source_bytes.get() - remaining.source,
    };
    let bytes = serde_json::to_vec_pretty(&manifest)?;
    charge(
        &mut remaining.staged,
        bytes.len() as u64,
        "forest LOD manifest bytes",
    )?;
    let marker = format!("{namespace}/index.json");
    write_staged(&loose, &marker, &bytes)?;
    let packed = stage.path().join("pack");
    let changed: Vec<_> = manifest
        .assets
        .iter()
        .map(|asset| asset.mesh.key.as_str())
        .chain([marker.as_str()])
        .collect();
    let stats = mundus_vfs::publish_delta(
        &Vfs::new(vec![Mount::loose(&loose)?]),
        &packed,
        DeltaPublication {
            marker: &marker,
            expected_marker: None,
            changed: &changed,
            removed: &[],
            aliases: &[],
            max_written_bytes: recipe.limits.write_bytes.get(),
        },
    )?;
    fs::rename(&packed, destination)?;
    println!(
        "Published {namespace} from {} source payload bytes ({stats:?})",
        manifest.source_payload_bytes
    );
    Ok(())
}

fn write_staged(root: &Path, key: &str, bytes: &[u8]) -> io::Result<()> {
    crate::staged_file(root, key)?.write_all(bytes)
}

fn bounded_record(source: &Vfs, key: &str, grant: u64) -> Result<Vec<u8>, Box<dyn Error>> {
    let len = source.resource_fingerprint(key, 0)?.fingerprint.len;
    if len > grant {
        return Err(format!("{key} exceeds its forest LOD record grant").into());
    }
    Ok(source.read_range_exact_measured(key, 0..len, len)?.bytes)
}

fn read_payload(
    vfs: &Vfs,
    key: &str,
    range: Range<u64>,
    len: u64,
    remaining: &mut u64,
) -> Result<Vec<u8>, Box<dyn Error>> {
    let admitted =
        Vfs::range_read_bound(range.clone(), len).ok_or("invalid packed forest LOD range")?;
    if admitted > *remaining {
        return Err(format!("{key} exceeds the remaining forest LOD input grant").into());
    }
    let read = vfs.read_range_exact_measured(key, range, len)?;
    charge(remaining, read.payload_bytes_read, key)?;
    Ok(read.bytes)
}

fn charge(remaining: &mut u64, bytes: u64, why: &str) -> Result<(), Box<dyn Error>> {
    *remaining = remaining
        .checked_sub(bytes)
        .ok_or_else(|| format!("{why} exceeds its forest LOD grant"))?;
    Ok(())
}

fn build_asset(
    vfs: &Vfs,
    donor: &ResolvedDonor<'_>,
    selection: &ForestGeometrySelection,
    namespace: &str,
    recipe: &ForestGeometryRecipe,
    bands: Option<&HlodDistanceBands>,
    remaining: &mut RemainingBytes,
) -> Result<(ForestGeometryAsset, Vec<u8>), Box<dyn Error>> {
    let source = donor.mesh();
    let material = donor.material();
    let profile = &recipe.profile;
    let limits = &recipe.limits;
    let source_triangles = (source.lod.indices / 3) as usize;
    if selection.opaque_128_components.is_some() && !material.alpha.is_opaque() {
        return Err(format!(
            "{} needs an opaque material for Cell128 geometry",
            donor.base().id
        )
        .into());
    }
    if source_triangles > limits.max_triangles_per_asset.get() {
        return Err(format!("{} exceeds the source triangle grant", donor.base().id).into());
    }
    let body = &source.payload;
    let bytes = read_payload(
        vfs,
        body.key,
        body.range.clone(),
        body.resource.len,
        &mut remaining.source,
    )?;
    let detail = source.asset.decode_lod(FOREST_SOURCE_LOD, &bytes)?;
    let mask = match (material.alpha, donor.texture()) {
        (BaseAlpha::Mask { cutoff }, Some(texture)) => {
            let width = texture.asset.width;
            let height = texture.asset.height;
            let len = u64::from(width)
                .checked_mul(u64::from(height))
                .and_then(|n| n.checked_mul(4))
                .ok_or("forest LOD mask size overflow")?;
            if len > limits.analysis_bytes_per_asset.get() {
                return Err("forest LOD base color mask exceeds the asset analysis grant".into());
            }
            let payload = &texture.payload;
            let bytes = read_payload(
                vfs,
                payload.key,
                0..len,
                payload.resource.len,
                &mut remaining.source,
            )?;
            Some(Alpha {
                width,
                height,
                cutoff,
                bytes,
            })
        }
        (BaseAlpha::Opaque {}, _) => None,
        _ => return Err("forest LOD mesh needs opaque or textured masked material".into()),
    };
    let far = bands.and_then(|bands| {
        let texture = donor.texture()?.asset;
        if !material.alpha.is_opaque()
            || donor.normal.is_some()
            || donor.metallic_roughness.is_some()
        {
            return None;
        }
        let far = OpaqueFarLods::new(
            &detail,
            source.asset.bounds,
            [texture.width, texture.height],
        )?;
        Some((far, bands))
    });
    let components = components(&detail, mask.is_some());
    let max_retained = selection
        .opaque_128_components
        .unwrap_or(selection.components[0])
        .get();
    let working_bytes = limits.analysis_bytes_per_asset.get();
    let analysis = (far.is_none()
        && selection.components[2].get() < components.len()
        && components.len() <= limits.max_components_per_asset.get())
    .then(|| {
        let stem = selection
            .opaque_128_components
            .map(|_| tallest(&detail.vertices, &components));
        silhouette::analyze(
            &detail.vertices,
            &components,
            mask.as_ref(),
            stem,
            max_retained.min(components.len()),
            working_bytes,
        )
    })
    .transpose()?;
    let simplifier =
        (far.is_none() && analysis.is_none() && source.asset.bounds.min != source.asset.bounds.max)
            .then(|| Simplifier::new(&detail, &source.asset.bounds))
            .transpose()?;
    let level_count = selection.levels().count();
    let mut mesh = MeshAsset {
        tangents: source.asset.tangents,
        id: format!("{profile}-{}-far", donor.base().id),
        key: format!("{namespace}/{}.mesh", donor.base().id),
        bounds: source.asset.bounds,
        skin: None,
        lods: Vec::with_capacity(level_count),
    };
    let mut levels = Vec::with_capacity(level_count);
    let mut payload = Vec::new();
    let mut previous_bound: f32 = 0.0;
    let mut previous_indices = detail.indices.len();
    let mut coverage = silhouette::exact();
    for (cell, authored_lod, count) in selection.levels() {
        let candidate = if let Some((far, bands)) = &far {
            far.candidate(
                bands.band(cell).exit_meters(),
                recipe.visual_quality,
                previous_indices,
                mesh.tangents,
            )
        } else {
            let candidate = if let Some(analysis) = &analysis {
                let count = count.min(components.len());
                let indices = analysis.order[..count]
                    .iter()
                    .flat_map(|&index| components[index].iter().copied())
                    .collect::<Vec<_>>();
                let coverage = analysis.coverage(count);
                (indices.len() < previous_indices && coverage.worst_iou_with_source_lod2 > 0.0)
                    .then_some((indices, coverage))
            } else if let Some(simplifier) = &simplifier {
                simplify_candidate(
                    simplifier,
                    &detail,
                    mask.as_ref(),
                    previous_indices,
                    cell,
                    working_bytes,
                )?
            } else {
                None
            };
            candidate.and_then(|(indices, coverage)| {
                let geometry = compact(&detail.vertices, indices, None, mesh.tangents).ok()?;
                Some((geometry, coverage))
            })
        };
        let candidate = candidate.filter(|(geometry, _)| geometry.validate(&mesh.bounds).is_ok());
        if let Some((geometry, quality)) = &candidate {
            previous_indices = geometry.indices.len();
            previous_bound = surface_bound(&detail, geometry)?.max(previous_bound);
            coverage = *quality;
        }
        if candidate.is_some() || mesh.lods.is_empty() {
            let geometry = candidate.as_ref().map_or(&detail, |(geometry, _)| geometry);
            let error = if mesh.lods.is_empty() {
                0.0
            } else {
                previous_bound
            };
            mesh.lods.push(lod(geometry, error)?);
            let level_bytes = mesh
                .geometry_bytes(mesh.lods.len() - 1)
                .ok_or("invalid derived forest LOD geometry length")?;
            charge(&mut remaining.staged, level_bytes, &mesh.key)?;
            write_geometry(&mut payload, geometry)?;
        }
        levels.push(ForestGeometryLevel {
            cell_meters: cell.width_meters(),
            authored_lod,
            variant_lod: mesh.lods.len() - 1,
            components: count,
            triangles: previous_indices / 3,
            source_error_m: if previous_bound == 0.0 {
                source.lod.error
            } else {
                round_bound(f64::from(source.lod.error) + f64::from(previous_bound))?
            },
            coverage,
        });
    }
    mesh.validate()?;
    if mesh.byte_len() != Some(payload.len() as u64) {
        return Err("derived forest LOD mesh length mismatch".into());
    }
    for level in 0..mesh.lods.len() {
        let range = mesh
            .range(level)
            .ok_or("invalid derived forest LOD range")?;
        mesh.decode_lod(level, &payload[range.start as usize..range.end as usize])?;
    }
    Ok((
        ForestGeometryAsset {
            base: donor.base().id.clone(),
            source_mesh: source.asset.id.clone(),
            source_lod: FOREST_SOURCE_LOD,
            source_geometry: donor.geometry_fingerprint(),
            source_material: donor.material_fingerprint(),
            source_mesh_body: body.resource.into(),
            source_triangles,
            source_bounds: mesh.bounds,
            color: material.color,
            alpha: material.alpha,
            texture: donor.texture().map(|texture| ForestGeometryTexture {
                asset: texture.asset.clone(),
                body: texture.payload.resource.into(),
            }),
            mesh,
            mesh_body: fingerprint(&payload),
            levels,
        },
        payload,
    ))
}

fn simplify_candidate(
    simplifier: &Simplifier,
    detail: &MeshGeometry,
    alpha: Option<&Alpha>,
    previous_indices: usize,
    cell: HlodLevel,
    working_bytes: u64,
) -> Result<Option<(Vec<u32>, ForestGeometryCoverage)>, Box<dyn Error>> {
    let (target_percent, error_fraction, min_worst, min_mean) = match cell {
        HlodLevel::Cell128 => (85, 0.01, 0.90, 0.97),
        HlodLevel::Cell256 => (70, 0.02, 0.86, 0.94),
        HlodLevel::Cell512 => (55, 0.04, 0.80, 0.90),
        HlodLevel::Cell1024 => (40, 0.08, 0.70, 0.85),
    };
    let target = LodTarget {
        triangles: u32::try_from((detail.indices.len() / 3 * target_percent / 100).max(1))?,
        error: (simplifier.extent * error_fraction) as f32,
    };
    let (indices, _) = simplifier.simplify(detail, &target)?;
    let minimum_saving = (previous_indices / 20).max(3);
    if indices.is_empty() || indices.len() > previous_indices - minimum_saving {
        return Ok(None);
    }
    let coverage = silhouette::compare(detail, &indices, alpha, working_bytes)?;
    let accepted = coverage.worst_iou_with_source_lod2 >= min_worst
        && coverage.mean_iou_with_source_lod2 >= min_mean;
    Ok(accepted.then_some((indices, coverage)))
}

/// Meshopt deduplication here identifies adjacency only. Winding, UVs and
/// normals are copied from the original indexed triangles when a part is kept.
fn components(mesh: &MeshGeometry, masked: bool) -> Vec<Vec<u32>> {
    let bits = |value: f32| if value == 0.0 { 0 } else { value.to_bits() };
    let keys: Vec<_> = mesh
        .vertices
        .iter()
        .map(|vertex| {
            let [x, y, z] = vertex.position.map(bits);
            let [u, v] = if masked { vertex.uv.map(bits) } else { [0; 2] };
            [x, y, z, u, v]
        })
        .collect();
    let (vertex_count, remap) = meshopt::generate_vertex_remap(&keys, None);
    let mut owners = vec![None; vertex_count];
    let mut parents: Vec<_> = (0..mesh.indices.len() / 3).collect();
    for (triangle, row) in mesh.indices.chunks_exact(3).enumerate() {
        let [a, b, c] = [row[0], row[1], row[2]].map(|index| remap[index as usize]);
        for vertex in [a, b, c] {
            let owner = &mut owners[vertex as usize];
            if let Some(other) = *owner {
                let end = root(&mut parents, triangle);
                parents[end] = root(&mut parents, other);
            } else {
                *owner = Some(triangle);
            }
        }
    }
    let mut groups = BTreeMap::<usize, Vec<u32>>::new();
    for (triangle, row) in mesh.indices.chunks_exact(3).enumerate() {
        groups
            .entry(root(&mut parents, triangle))
            .or_default()
            .extend_from_slice(row);
    }
    groups.into_values().collect()
}

fn root(parents: &mut [usize], mut index: usize) -> usize {
    while parents[index] != index {
        parents[index] = parents[parents[index]];
        index = parents[index];
    }
    index
}

fn tallest(vertices: &[MeshVertex], components: &[Vec<u32>]) -> usize {
    let vertical_span = |indices: &[u32]| {
        let (low, high) = indices
            .iter()
            .map(|&index| vertices[index as usize].position[1])
            .fold((f32::INFINITY, f32::NEG_INFINITY), |(low, high), y| {
                (low.min(y), high.max(y))
            });
        high - low
    };
    components
        .iter()
        .enumerate()
        .max_by(|a, b| vertical_span(a.1).total_cmp(&vertical_span(b.1)))
        .map_or(0, |entry| entry.0)
}

/// A kept vertex is on the target surface. The largest edge distance to that
/// vertex bounds an entire removed triangle by convexity.
fn surface_bound(source: &MeshGeometry, target: &MeshGeometry) -> Result<f32, Box<dyn Error>> {
    let positions = |mesh: &MeshGeometry, row: &[u32]| {
        [row[0], row[1], row[2]].map(|id| mesh.vertices[id as usize].position)
    };
    let triangle_key = |points: [[f32; 3]; 3]| {
        let mut key = points.map(|point| point.map(f32::to_bits));
        key.sort_unstable();
        key
    };
    let kept: BTreeSet<_> = target
        .indices
        .chunks_exact(3)
        .map(|row| triangle_key(positions(target, row)))
        .collect();
    let square = |p: [f32; 3], q: [f32; 3]| {
        p.into_iter()
            .zip(q)
            .map(|(p, q)| (f64::from(p) - f64::from(q)).powi(2))
            .sum::<f64>()
    };
    let upper = source
        .indices
        .chunks_exact(3)
        .map(|row| {
            let points = positions(source, row);
            if kept.contains(&triangle_key(points)) {
                return 0.0;
            }
            target
                .vertices
                .iter()
                .map(|vertex| {
                    points
                        .into_iter()
                        .map(|point| square(point, vertex.position))
                        .fold(0.0, f64::max)
                })
                .fold(f64::INFINITY, f64::min)
        })
        .fold(0.0, f64::max);
    round_bound(upper.sqrt())
}

fn round_bound(value: f64) -> Result<f32, Box<dyn Error>> {
    let rounded = (value as f32).next_up();
    if !rounded.is_finite() {
        return Err("forest LOD conservative geometric bound exceeds f32".into());
    }
    Ok(rounded)
}
