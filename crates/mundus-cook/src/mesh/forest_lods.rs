//! Cook shared far forest mesh series from effective packed donors.

mod silhouette;

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::io::Write;
use std::num::{NonZeroU64, NonZeroUsize};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::{fs, io};

use mundus_vfs::{DeltaPublication, Mount, ResourceFingerprint, Vfs};
use mundus_world::hlod::HlodReadBudget;
use mundus_world::hlod::donors::{
    DonorCoverage, DonorRecipe, DonorResolver, DonorSelection, ResolvedDonor,
};
use mundus_world::{
    BaseAlpha, MeshAsset, MeshGeometry, MeshVertex, TextureAsset, WORLD_INDEX_KEY, WorldIndex,
    WorldRepresentation,
};
use serde::{Deserialize, Serialize};

use super::{compact, lod, write_geometry};
use silhouette::{Alpha, Coverage};

const VERSION: u32 = 1;
const SOURCE_LOD: usize = 2;
const RECIPE_BYTES: u64 = 1 << 20;
const CELL_WIDTHS: [u32; 3] = [256, 512, 1024];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Recipe {
    version: u32,
    world: String,
    profile: String,
    assets: Vec<Selection>,
    limits: Limits,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    base: String,
    /// Nested complete component counts at 256 m, 512 m and 1024 m.
    components: [NonZeroUsize; 3],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Limits {
    max_assets: NonZeroUsize,
    max_components_per_asset: NonZeroUsize,
    max_triangles_per_asset: NonZeroUsize,
    source_bytes: NonZeroU64,
    world_bytes: NonZeroU64,
    analysis_bytes_per_asset: NonZeroU64,
    staged_bytes: NonZeroU64,
    write_bytes: NonZeroU64,
}

struct RemainingBytes {
    source: u64,
    staged: u64,
}

#[derive(Serialize)]
struct Manifest<'a> {
    version: u32,
    world: &'a str,
    profile: &'a str,
    recipe: Fingerprint,
    assets: Vec<FarAsset<'a>>,
    source_payload_bytes: u64,
}

#[derive(Serialize)]
struct FarAsset<'a> {
    base: &'a str,
    source_mesh: &'a str,
    source_lod: usize,
    source_geometry: [u8; 32],
    source_material: [u8; 32],
    source_mesh_body: Fingerprint,
    source_triangles: usize,
    source_bounds: mundus_world::Bounds,
    color: [f32; 3],
    alpha: BaseAlpha,
    texture: Option<TextureReference<'a>>,
    mesh: MeshAsset,
    mesh_body: Fingerprint,
    levels: Vec<Level>,
}

#[derive(Serialize)]
struct TextureReference<'a> {
    asset: &'a TextureAsset,
    body: Fingerprint,
}

#[derive(Serialize)]
struct Level {
    cell_meters: u32,
    authored_lod: usize,
    variant_lod: usize,
    components: usize,
    triangles: usize,
    /// Conservative geometric bound relative to the original ordinary LOD 0.
    source_error_m: f32,
    coverage: Coverage,
}

#[derive(Serialize)]
struct Fingerprint {
    len: u64,
    digest: [u8; 32],
}

impl From<ResourceFingerprint> for Fingerprint {
    fn from(body: ResourceFingerprint) -> Self {
        Self {
            len: body.len,
            digest: body.digest,
        }
    }
}

impl Fingerprint {
    fn of(bytes: &[u8]) -> Self {
        Self {
            len: bytes.len() as u64,
            digest: *blake3::hash(bytes).as_bytes(),
        }
    }
}

pub(crate) fn run(args: &[PathBuf]) -> Result<(), Box<dyn Error>> {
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
        mundus_cook::hlod::dedicated_output(destination, inputs.iter().map(PathBuf::as_path))?;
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

fn cook(source: &Vfs, recipe_key: &str, destination: &Path) -> Result<(), Box<dyn Error>> {
    if !source.is_packed_snapshot() {
        return Err("forest LOD cook requires immutable packed donors".into());
    }
    let recipe_bytes = bounded_record(source, recipe_key, RECIPE_BYTES)?;
    let recipe: Recipe = serde_json::from_slice(&recipe_bytes)?;
    if recipe.version != VERSION {
        return Err(format!(
            "unsupported forest LOD recipe version {}, expected {VERSION}",
            recipe.version
        )
        .into());
    }
    if recipe.assets.is_empty() || recipe.assets.len() > recipe.limits.max_assets.get() {
        return Err("forest LOD recipe exceeds its asset grant or is empty".into());
    }
    let selections: BTreeMap<_, _> = recipe
        .assets
        .iter()
        .map(|selection| (selection.base.as_str(), selection))
        .collect();
    if selections.len() != recipe.assets.len() {
        return Err("duplicate forest LOD base in recipe".into());
    }
    let world_bytes = bounded_record(source, WORLD_INDEX_KEY, recipe.limits.world_bytes.get())?;
    let world = WorldIndex::from_bytes(&world_bytes)?;
    if world.id != recipe.world || world.representation != WorldRepresentation::Cooked {
        return Err("forest LOD recipe requires the exact cooked world".into());
    }
    let resolver = DonorResolver::new(source, &world);
    let donors = resolver.resolve(
        DonorRecipe {
            name: "forest-far-geometry",
            version: VERSION,
            profile: &recipe.profile,
            tier: SOURCE_LOD as u32,
        },
        selections.keys().map(|&base| DonorSelection {
            base,
            mesh_lod: SOURCE_LOD,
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
            &recipe.profile,
            &recipe.limits,
            &mut remaining,
        )?;
        crate::staged_file(&loose, &asset.mesh.key)?.write_all(&payload)?;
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
    let manifest = Manifest {
        version: VERSION,
        world: &recipe.world,
        profile: &recipe.profile,
        recipe: Fingerprint::of(&recipe_bytes),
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
    crate::staged_file(&loose, &marker)?.write_all(&bytes)?;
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

fn build_asset<'a>(
    vfs: &Vfs,
    donor: &ResolvedDonor<'a>,
    selection: &Selection,
    namespace: &str,
    profile: &str,
    limits: &Limits,
    remaining: &mut RemainingBytes,
) -> Result<(FarAsset<'a>, Vec<u8>), Box<dyn Error>> {
    let source = donor.mesh();
    let source_triangles = (source.lod.indices / 3) as usize;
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
    let detail = source.asset.decode_lod(SOURCE_LOD, &bytes)?;
    let mask = match (donor.base().alpha, donor.texture()) {
        (BaseAlpha::Mask { cutoff }, Some(texture)) => {
            let width = texture.asset.width as u64;
            let height = texture.asset.height as u64;
            let len = width
                .checked_mul(height)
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
                width: width as usize,
                height: height as usize,
                cutoff,
                bytes,
            })
        }
        (BaseAlpha::Opaque {}, _) => None,
        _ => return Err("forest LOD mesh needs opaque or textured masked material".into()),
    };
    let components = components(&detail, mask.is_some())?;
    let counts = selection.components.map(NonZeroUsize::get);
    if components.len() > limits.max_components_per_asset.get()
        || counts[0] >= components.len()
        || !counts.windows(2).all(|pair| pair[0] > pair[1])
    {
        return Err(format!(
            "{} has invalid component coverage or exceeded its component grant",
            donor.base().id
        )
        .into());
    }
    let stem = if mask.is_none() {
        Some(tallest(&detail.vertices, &components))
    } else {
        None
    };
    let analysis = silhouette::analyze(
        &detail.vertices,
        &components,
        mask.as_ref(),
        stem,
        counts[0],
        limits.analysis_bytes_per_asset.get(),
    )?;
    let mut mesh = MeshAsset {
        id: format!("{profile}-{}-far", donor.base().id),
        key: format!("{namespace}/{}.mesh", donor.base().id),
        bounds: source.asset.bounds,
        skin: None,
        lods: Vec::with_capacity(CELL_WIDTHS.len()),
    };
    let mut levels = Vec::new();
    let mut payload = Vec::new();
    let mut previous_bound: f32 = 0.0;
    for (variant_lod, (cell_meters, count)) in CELL_WIDTHS.into_iter().zip(counts).enumerate() {
        let indices = analysis.order[..count]
            .iter()
            .flat_map(|&index| components[index].iter().copied())
            .collect();
        let geometry = compact(&detail.vertices, indices, None)?;
        geometry.validate(&mesh.bounds)?;
        let bound = surface_bound(&detail, &geometry)?.max(previous_bound);
        previous_bound = bound;
        mesh.lods
            .push(lod(&geometry, if variant_lod == 0 { 0.0 } else { bound })?);
        let level_bytes = mesh
            .geometry_bytes(variant_lod)
            .ok_or("invalid derived forest LOD geometry length")?;
        charge(&mut remaining.staged, level_bytes, &mesh.key)?;
        write_geometry(&mut payload, &geometry)?;
        levels.push(Level {
            cell_meters,
            authored_lod: variant_lod + SOURCE_LOD + 1,
            variant_lod,
            components: count,
            triangles: geometry.indices.len() / 3,
            source_error_m: round_bound(f64::from(source.lod.error) + f64::from(bound))?,
            coverage: analysis.coverage(count)?,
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
        FarAsset {
            base: &donor.base().id,
            source_mesh: &source.asset.id,
            source_lod: SOURCE_LOD,
            source_geometry: donor.geometry_fingerprint(),
            source_material: donor.material_fingerprint(),
            source_mesh_body: body.resource.into(),
            source_triangles,
            source_bounds: mesh.bounds,
            color: donor.base().color,
            alpha: donor.base().alpha,
            texture: donor.texture().map(|texture| TextureReference {
                asset: texture.asset,
                body: texture.payload.resource.into(),
            }),
            mesh,
            mesh_body: Fingerprint::of(&payload),
            levels,
        },
        payload,
    ))
}

/// Meshopt deduplication here identifies adjacency only. Winding, UVs and
/// normals are copied from the original indexed triangles when a part is kept.
fn components(mesh: &MeshGeometry, masked: bool) -> Result<Vec<Vec<u32>>, Box<dyn Error>> {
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
    let mut winding = BTreeMap::new();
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
        if masked {
            let mut key = [a, b, c];
            key.sort_unstable();
            let reverse = ((a > b) as usize + (a > c) as usize + (b > c) as usize) % 2;
            winding.entry(key).or_insert([0u32; 2])[reverse] += 1;
        }
    }
    if winding.values().any(|&pair| pair != [1, 1]) {
        return Err("masked forest mesh is missing its exact reverse-wound card faces".into());
    }
    let mut groups = BTreeMap::<usize, Vec<u32>>::new();
    for (triangle, row) in mesh.indices.chunks_exact(3).enumerate() {
        groups
            .entry(root(&mut parents, triangle))
            .or_default()
            .extend_from_slice(row);
    }
    Ok(groups.into_values().collect())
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
