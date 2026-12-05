use std::error::Error;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Write};
use std::mem::size_of;
use std::path::Path;

use meshopt::{SimplifyOptions, VertexDataAdapter};
use mundus_world::{Bounds, MeshAsset, MeshGeometry, MeshLod, MeshSkin, MeshVertex, SkinLayout};
use serde::Deserialize;

pub mod forest_lods;
pub mod shadow;
mod tangents;
pub mod vegetation;
mod vegetation_geometry;
pub(crate) use vegetation_geometry::FoliageMask;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MeshSource {
    id: String,
    key: String,
    geometry: MeshGeometry,
    #[serde(default)]
    tangents: bool,
    #[serde(default)]
    lod_targets: Vec<LodTarget>,
    #[serde(default)]
    authored_lods: Vec<AuthoredLod>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AuthoredLod {
    geometry: MeshGeometry,
    /// Authored geometric error relative to LOD 0, in local meters.
    error: f32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LodTarget {
    triangles: u32,
    /// Maximum simplification error in local meters.
    error: f32,
}

pub fn convert_mesh(source: &Path, destination: &Path) -> Result<(), Box<dyn Error>> {
    let source: MeshSource = serde_json::from_reader(BufReader::new(File::open(source)?))?;
    let MeshSource {
        id,
        key,
        geometry,
        tangents,
        lod_targets,
        authored_lods,
    } = source;
    if !authored_lods.is_empty() {
        if !lod_targets.is_empty() {
            return Err("authored_lods and lod_targets cannot both supply LODs".into());
        }
        if geometry.skin.is_some() || authored_lods.iter().any(|lod| lod.geometry.skin.is_some()) {
            return Err("authored LODs require static geometry at every level".into());
        }
    }
    if geometry.skin.is_some() && !lod_targets.is_empty() {
        return Err("automatic skinned LOD simplification is unsupported".into());
    }
    let (bounds, palette_bound) = geometry_bounds(&geometry)?;
    geometry.validate(&bounds)?;
    let rig_bytes = geometry
        .skin
        .as_ref()
        .map(|s| serde_json::to_vec(&s.rig))
        .transpose()?;
    let skin = geometry
        .skin
        .as_ref()
        .zip(rig_bytes.as_ref())
        .zip(palette_bound)
        .map(|((s, bytes), palette_translation_bound)| SkinLayout {
            joint_count: s.rig.joints.len() as u32, // validated u16 palette
            rig_bytes: bytes.len() as u64,
            palette_translation_bound,
        });

    let mut asset = MeshAsset {
        id,
        key,
        bounds,
        tangents,
        skin,
        lods: vec![lod(&geometry, 0.0)?],
    };
    asset.validate()?;
    validate_targets(&lod_targets, asset.lods[0].indices / 3)?;
    match fs::symlink_metadata(destination) {
        Ok(_) => return Err("mesh output directory already exists".into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }

    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let stage = tempfile::Builder::new()
        .prefix(".mesh-")
        .tempdir_in(parent)?;
    let payload_path = stage.path().join("payload").join(&asset.key);
    let mut payload = BufWriter::new(super::staged_file(
        &stage.path().join("payload"),
        &asset.key,
    )?);

    let MeshGeometry {
        vertices,
        indices,
        skin,
        ..
    } = geometry;
    let detail = compact(&vertices, indices, skin, tangents)?;
    drop(vertices);
    let (bounds, _) = geometry_bounds(&detail)?;
    asset.bounds = bounds;
    detail.validate(&bounds)?;
    asset.lods[0] = lod(&detail, 0.0)?;
    write_geometry(&mut payload, &detail)?;
    if let Some(bytes) = rig_bytes {
        payload.write_all(&bytes)?;
    }

    if !lod_targets.is_empty() {
        let simplifier = Simplifier::new(&detail, &bounds)?;
        for (index, target) in lod_targets.iter().enumerate() {
            let (indices, error) = simplifier.simplify(&detail, target)?;
            let finer = asset.lods.last().expect("LOD 0 is always present");
            if u32::try_from(indices.len())? >= finer.indices {
                return Err(format!(
                    "mesh {} LOD {} did not reduce the previous level within its error and topology limits",
                    asset.id, index + 1
                ).into());
            }
            let geometry = compact(&detail.vertices, indices, None, tangents)?;
            geometry.validate(&bounds)?;
            asset.lods.push(lod(&geometry, error.max(finer.error))?);
            write_geometry(&mut payload, &geometry)?;
        }
    }

    for AuthoredLod { geometry, error } in authored_lods {
        // Validate every authored vertex before compaction discards unreferenced ones.
        geometry.validate(&bounds)?;
        let geometry = compact(&geometry.vertices, geometry.indices, None, tangents)?;
        let level = lod(&geometry, error)?;
        if level.indices >= asset.lods.last().expect("LOD 0 is always present").indices {
            return Err(format!(
                "invalid LOD order for mesh {} at {}",
                asset.id,
                asset.lods.len()
            )
            .into());
        }
        asset.lods.push(level);
        write_geometry(&mut payload, &geometry)?;
    }
    asset.validate()?;
    finish_file(payload)?;
    if Some(fs::metadata(&payload_path)?.len()) != asset.byte_len() {
        return Err("mesh payload length differs from its descriptor".into());
    }
    let mut descriptor = BufWriter::new(File::create(stage.path().join("mesh.json"))?);
    serde_json::to_writer_pretty(&mut descriptor, &asset)?;
    descriptor.write_all(b"\n")?;
    finish_file(descriptor)?;
    // A directory rename publishes the validated payload and descriptor as one product.
    fs::rename(stage.path(), destination)?;
    println!("Wrote mesh {} with {} LODs", asset.id, asset.lods.len());
    Ok(())
}

fn validate_targets(targets: &[LodTarget], detail_triangles: u32) -> Result<(), Box<dyn Error>> {
    let mut previous_triangles = detail_triangles;
    let mut previous_error = 0.0;
    for (index, target) in targets.iter().enumerate() {
        if target.triangles == 0
            || target.triangles >= previous_triangles
            || !target.error.is_finite()
            || target.error < previous_error
        {
            return Err(format!("invalid mesh LOD target {}", index + 1).into());
        }
        previous_triangles = target.triangles;
        previous_error = target.error;
    }
    Ok(())
}

pub(crate) fn geometry_bounds(
    geometry: &MeshGeometry,
) -> Result<(Bounds, Option<f64>), mundus_world::WorldError> {
    if let Some(skin) = &geometry.skin {
        let (bounds, palette) = skin.bounds_and_palette(&geometry.vertices)?;
        return Ok((bounds, Some(palette)));
    }
    let mut bounds = Bounds {
        min: [f32::INFINITY; 3],
        max: [f32::NEG_INFINITY; 3],
    };
    for vertex in &geometry.vertices {
        for (axis, value) in vertex.position.into_iter().enumerate() {
            bounds.min[axis] = bounds.min[axis].min(value);
            bounds.max[axis] = bounds.max[axis].max(value);
        }
    }
    Ok((bounds, None))
}

fn lod(geometry: &MeshGeometry, error: f32) -> Result<MeshLod, Box<dyn Error>> {
    Ok(MeshLod {
        vertices: u32::try_from(geometry.vertices.len())?,
        indices: u32::try_from(geometry.indices.len())?,
        error,
    })
}

struct Simplifier {
    positions: Vec<[f32; 3]>,
    attributes: Vec<f32>,
    locks: Vec<bool>,
    extent: f64,
}

impl Simplifier {
    fn new(geometry: &MeshGeometry, bounds: &Bounds) -> Result<Self, Box<dyn Error>> {
        let extent = bounds
            .max
            .into_iter()
            .zip(bounds.min)
            .map(|(max, min)| f64::from(max) - f64::from(min))
            .fold(0.0, f64::max);
        if extent == 0.0 {
            return Err("mesh with coincident positions cannot be simplified".into());
        }

        let mut uv_min = [f64::INFINITY; 2];
        let mut uv_max = [f64::NEG_INFINITY; 2];
        for vertex in &geometry.vertices {
            for (axis, value) in vertex.uv.into_iter().map(f64::from).enumerate() {
                uv_min[axis] = uv_min[axis].min(value);
                uv_max[axis] = uv_max[axis].max(value);
            }
        }
        let uv_scale = (uv_max[0] - uv_min[0]).max(uv_max[1] - uv_min[1]).max(1.0);

        let count = geometry.vertices.len();
        let mut positions = Vec::new();
        let mut attributes = Vec::new();
        let mut locks = Vec::new();
        positions.try_reserve_exact(count)?;
        attributes.try_reserve_exact(
            count
                .checked_mul(5)
                .ok_or("mesh attributes exceed address space")?,
        )?;
        locks.try_reserve_exact(count)?;
        for vertex in &geometry.vertices {
            // Normalize in f64 to keep extreme finite input inside the native f32 metric.
            positions.push(std::array::from_fn(|axis| {
                ((f64::from(vertex.position[axis]) - f64::from(bounds.min[axis])) / extent) as f32
            }));
            attributes.extend(vertex.normal);
            attributes.extend(
                (0..2).map(|axis| ((f64::from(vertex.uv[axis]) - uv_min[axis]) / uv_scale) as f32),
            );
        }
        // The wrapper expects one lock per vertex. LockBorder below protects open boundaries.
        locks.resize(count, false);
        Ok(Self {
            positions,
            attributes,
            locks,
            extent,
        })
    }

    fn simplify(
        &self,
        geometry: &MeshGeometry,
        target: &LodTarget,
    ) -> Result<(Vec<u32>, f32), Box<dyn Error>> {
        let positions = VertexDataAdapter::new(
            meshopt::typed_to_bytes(&self.positions),
            size_of::<[f32; 3]>(),
            0,
        )?;
        let mut error = 0.0;
        let target_indices = usize::try_from(
            target
                .triangles
                .checked_mul(3)
                .ok_or("mesh LOD target overflows")?,
        )?;
        let target_error = (f64::from(target.error) / self.extent).min(1.0) as f32;
        // Default seam handling keeps discontinuities. Each mesh has one material partition.
        let indices = meshopt::simplify_with_attributes_and_locks(
            &geometry.indices,
            &positions,
            &self.attributes,
            &[0.5, 0.5, 0.5, 0.25, 0.25],
            size_of::<[f32; 5]>(),
            &self.locks,
            target_indices,
            target_error,
            SimplifyOptions::LockBorder,
            Some(&mut error),
        );
        let error = (f64::from(error) * self.extent) as f32;
        if !error.is_finite() || error < 0.0 {
            return Err("mesh simplifier produced an invalid error".into());
        }
        Ok((indices, error))
    }
}

fn compact(
    vertices: &[MeshVertex],
    mut indices: Vec<u32>,
    skin: Option<MeshSkin>,
    tangents: bool,
) -> Result<MeshGeometry, Box<dyn Error>> {
    if indices.is_empty()
        || !indices.len().is_multiple_of(3)
        || indices
            .iter()
            .any(|&index| usize::try_from(index).map_or(true, |index| index >= vertices.len()))
    {
        return Err("invalid triangles for mesh compaction".into());
    }

    const _: () = assert!(size_of::<MeshVertex>() == 32);
    meshopt::optimize_vertex_cache_in_place(&mut indices, vertices.len());
    let mut geometry = if let Some(mut skin) = skin {
        // Optimize source ordinals as the fetch stream. The same output mapping
        // selects every vertex attribute, including when holes were removed.
        let ordinals: Vec<_> = (0..u32::try_from(vertices.len())?).collect();
        let order = meshopt::optimize_vertex_fetch(&mut indices, &ordinals);
        let vertices = order.iter().map(|&i| vertices[i as usize]).collect();
        skin.influences = order.iter().map(|&i| skin.influences[i as usize]).collect();
        MeshGeometry {
            tangents: Vec::new(),
            vertices,
            indices,
            skin: Some(skin),
        }
    } else {
        let vertices = meshopt::optimize_vertex_fetch(&mut indices, vertices);
        MeshGeometry {
            tangents: Vec::new(),
            vertices,
            indices,
            skin: None,
        }
    };
    if tangents {
        tangents::generate(&mut geometry)?;
    }
    Ok(geometry)
}

pub(crate) fn write_geometry(output: &mut impl Write, geometry: &MeshGeometry) -> io::Result<()> {
    for (i, vertex) in geometry.vertices.iter().enumerate() {
        for component in vertex
            .position
            .into_iter()
            .chain(vertex.normal)
            .chain(vertex.uv)
        {
            output.write_all(&component.to_le_bytes())?;
        }
        if let Some(tangent) = geometry.tangents.get(i) {
            for value in tangent {
                output.write_all(&value.to_le_bytes())?;
            }
        }
        if let Some(skin) = &geometry.skin {
            let influence = skin.influences[i];
            for joint in influence.joints {
                output.write_all(&joint.to_le_bytes())?;
            }
            for weight in influence.weights {
                output.write_all(&weight.to_le_bytes())?;
            }
        }
    }
    for index in &geometry.indices {
        output.write_all(&index.to_le_bytes())?;
    }
    Ok(())
}

fn finish_file(mut output: BufWriter<File>) -> io::Result<()> {
    output.flush()?;
    output.get_ref().sync_all()
}
