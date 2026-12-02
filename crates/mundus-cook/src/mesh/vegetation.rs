//! Prepare color LODs for classified, rigid foliage from effective source assets.

use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::io::{self, Write};
use std::path::Path;

use mundus_vfs::{ResourceFingerprint, Vfs};
use mundus_world::records_native::SurfaceTable;
use mundus_world::{
    BaseAlpha, BaseGeometry, LodCategories, LodMaterial, MeshAsset, MeshGeometry, TextureAsset,
    TextureFormat, WORLD_INDEX_KEY, WorldError, WorldIndex,
};
use serde::{Deserialize, Serialize};

use crate::cache::ProductCache;
use crate::{staged_file, texture};

use super::vegetation_geometry::{self, FoliageTexture, OpaqueCrown};
use super::{lod, write_geometry};

mod sources;
pub use sources::{restore_stale, restore_stale_with_surfaces};

const CATEGORY: &str = "forest-tree";
const PRODUCT_NAMESPACE: &str = "vegetation-lods";

#[derive(Debug, Default)]
pub struct Prepared {
    pub bases: usize,
    pub trimmed: usize,
    pub opaque: usize,
    pub assets: Vec<(String, ResourceFingerprint)>,
    pub index: Option<ResourceFingerprint>,
}

/// Write a small overlay with the revised catalog and new payloads. A successful
/// empty result leaves the input catalog in effect. The owner publishes the
/// overlay only after this function returns successfully.
pub fn prepare(
    source: &Vfs,
    world: &mut WorldIndex,
    output: &Path,
    cache: Option<&mut ProductCache>,
) -> Result<Prepared, Box<dyn Error>> {
    prepare_with_surfaces(source, world, output, cache, None)
}

/// Use resolved surface inputs when selecting and fingerprinting foliage
/// variants. The cooked index retains its original inline LOD0 values.
pub fn prepare_with_surfaces(
    source: &Vfs,
    world: &mut WorldIndex,
    output: &Path,
    mut cache: Option<&mut ProductCache>,
    surfaces: Option<&SurfaceTable>,
) -> Result<Prepared, Box<dyn Error>> {
    let category_key = LodCategories::key(&world.id);
    let category_bytes = match source.read(&category_key) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Prepared::default()),
        Err(error) => return Err(error.into()),
    };
    let categories = LodCategories::from_bytes(world, &category_bytes)?;
    let Some(category) = categories.category(CATEGORY) else {
        return Ok(Prepared::default());
    };
    let mut prepared = Prepared::default();
    let mut variants: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut source_bindings = Vec::new();
    for ((mesh_slot, texture_slot, cutoff, allow_opaque), bases) in
        source_groups(world, category.mesh_slots(), surfaces)
    {
        let mesh = &world.meshes[mesh_slot];
        let input = Inputs {
            mesh,
            texture: &world.textures[texture_slot],
            cutoff: f32::from_bits(cutoff),
            allow_opaque,
        };
        let source_mesh_id = mesh.id.clone();
        let fingerprints = input.fingerprints(source)?;
        let key = fingerprints.key(&input)?;
        let mut compile = || {
            compile(source, &input, fingerprints, key).map_err(|error| {
                WorldError::Invalid(format!("vegetation LOD {}: {error}", input.mesh.id))
            })
        };
        let product = match &mut cache {
            Some(cache) => cache.vegetation_lod(key, &mut compile)?,
            None => compile()?,
        };
        if product.is_empty() {
            continue;
        }
        let header = stage_product(output, &product, &mut prepared)?;
        let mesh_id = header.mesh.id.clone();
        variants
            .entry(source_mesh_id.clone())
            .or_default()
            .push(mesh_id.clone());
        for slot in bases {
            let projected = surfaces.map(|table| table.base(slot, world));
            let effective = projected.as_deref().unwrap_or(&world.base_objects[slot]);
            source_bindings.push(sources::Binding::new(effective, &source_mesh_id, &mesh_id)?);
            let surface = effective.material_at(0);
            let trimmed = header.trimmed.then(|| LodMaterial {
                color: surface.color,
                alpha: surface.alpha,
                base_color_texture: surface.base_color_texture.map(str::to_owned),
                normal_texture: surface.normal_texture.map(str::to_owned),
                metallic_roughness_texture: surface.metallic_roughness_texture.map(str::to_owned),
            });
            let color = surface.color;
            let base = &mut world.base_objects[slot];
            base.geometry = BaseGeometry::Mesh {
                mesh: mesh_id.clone(),
            };
            if let Some(trimmed) = trimmed {
                base.lod_materials.insert(1, trimmed);
            }
            if let Some((level, texture)) = &header.opaque {
                base.lod_materials.insert(
                    *level,
                    LodMaterial {
                        color,
                        alpha: BaseAlpha::Opaque {},
                        base_color_texture: Some(texture.id.clone()),
                        normal_texture: None,
                        metallic_roughness_texture: None,
                    },
                );
            }
            prepared.bases += 1;
        }
        prepared.trimmed += usize::from(header.trimmed);
        if let Some((_, texture)) = header.opaque {
            world.textures.push(texture);
            prepared.opaque += 1;
        }
        world.meshes.push(header.mesh);
    }
    if prepared.bases > 0 {
        let bytes = serde_json::to_vec(world)?;
        WorldIndex::from_bytes(&bytes)?;
        staged_file(output, WORLD_INDEX_KEY)?.write_all(&bytes)?;
        prepared.index = Some(ResourceFingerprint::from_bytes(&bytes));
        let categories = LodCategories::with_mesh_variants(world, &category_bytes, &variants)?;
        staged_file(output, &category_key)?.write_all(&categories)?;
        sources::stage(output, &world.id, source_bindings)?;
    }
    Ok(prepared)
}

// Different cutoffs or textures sharing a source mesh may produce different
// geometry, while aliases of the same clipping inputs need only one payload.
type SourceGroups = BTreeMap<(usize, usize, u32, bool), Vec<usize>>;

fn source_groups(
    world: &WorldIndex,
    forest_slots: &[usize],
    surfaces: Option<&SurfaceTable>,
) -> SourceGroups {
    let meshes: HashMap<_, _> = forest_slots
        .iter()
        .copied()
        .filter(|&slot| world.meshes[slot].skin.is_none())
        .map(|slot| (world.meshes[slot].id.as_str(), slot))
        .collect();
    let textures: HashMap<_, _> = world
        .textures
        .iter()
        .enumerate()
        .map(|(slot, texture)| (texture.id.as_str(), slot))
        .collect();
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for (slot, canonical) in world.base_objects.iter().enumerate() {
        let projected = surfaces.map(|table| table.base(slot, world));
        let base = projected.as_deref().unwrap_or(canonical);
        if !base.lod_materials.is_empty() {
            continue;
        }
        let (BaseGeometry::Mesh { mesh }, BaseAlpha::Mask { cutoff }, Some(texture)) = (
            &base.geometry,
            base.alpha,
            base.base_color_texture.as_deref(),
        ) else {
            continue;
        };
        if let (Some(&mesh), Some(&texture)) = (meshes.get(mesh.as_str()), textures.get(texture)) {
            let allow_opaque =
                base.normal_texture.is_none() && base.metallic_roughness_texture.is_none();
            groups
                .entry((mesh, texture, cutoff.to_bits(), allow_opaque))
                .or_default()
                .push(slot);
        }
    }
    groups
}

struct Inputs<'a> {
    mesh: &'a MeshAsset,
    texture: &'a TextureAsset,
    cutoff: f32,
    allow_opaque: bool,
}

#[derive(Clone, Copy)]
struct Fingerprints {
    mesh: ResourceFingerprint,
    texture: ResourceFingerprint,
}

impl Inputs<'_> {
    fn fingerprints(&self, source: &Vfs) -> io::Result<Fingerprints> {
        let exact = |key, len| -> io::Result<_> {
            let body = source.resource_fingerprint(key, len)?.fingerprint;
            if body.len != len {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("incorrect source length for {key}"),
                ));
            }
            Ok(body)
        };
        Ok(Fingerprints {
            mesh: exact(
                &self.mesh.key,
                self.mesh.byte_len().expect("validated mesh"),
            )?,
            texture: exact(
                &self.texture.key,
                self.texture.layout().expect("validated texture").byte_len(),
            )?,
        })
    }
}

impl Fingerprints {
    fn key(self, inputs: &Inputs<'_>) -> Result<[u8; 32], serde_json::Error> {
        let mut hash = blake3::Hasher::new_derive_key("mundus.vegetation-lods/v1");
        let descriptors = serde_json::to_vec(&(
            inputs.mesh,
            inputs.texture,
            inputs.cutoff,
            inputs.allow_opaque,
        ))?;
        Ok(*hash
            .update(&self.mesh.digest)
            .update(&self.texture.digest)
            .update(&descriptors)
            .finalize()
            .as_bytes())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Product {
    mesh: MeshAsset,
    trimmed: bool,
    opaque: Option<(usize, TextureAsset)>,
}

fn compile(
    source: &Vfs,
    input: &Inputs<'_>,
    fingerprints: Fingerprints,
    key: [u8; 32],
) -> Result<Vec<u8>, Box<dyn Error>> {
    let mesh = input.mesh;
    let payload = read_body(source, &mesh.key, fingerprints.mesh)?;
    let texture_body = read_body(source, &input.texture.key, fingerprints.texture)?;
    let width = input.texture.width;
    let height = input.texture.height;
    let top_bytes = usize::try_from(u64::from(width) * u64::from(height) * 4)?;
    let foliage = FoliageTexture {
        width,
        height,
        rgba: &texture_body[..top_bytes],
    };
    let decode = |level| {
        let range = mesh.range(level).expect("selected existing LOD");
        mesh.decode_lod(level, &payload[range.start as usize..range.end as usize])
    };
    let detail = decode(0)?;
    let middle = (mesh.lods.len() > 1).then(|| decode(1)).transpose()?;
    let reference = (mesh.lods.len() > 2)
        .then(|| decode(mesh.lods.len() - 1))
        .transpose()?;
    let mut trimmed = vegetation_geometry::trim(
        middle.as_ref().unwrap_or(&detail),
        &foliage,
        input.cutoff,
        mesh.tangents,
    )?;
    let mut opaque = if input.allow_opaque {
        vegetation_geometry::opaque(
            &detail,
            reference.as_ref().or(middle.as_ref()).unwrap_or(&detail),
            &foliage,
            input.cutoff,
            mesh.tangents,
        )?
    } else {
        None
    };
    // Generated candidates can discard coverage but must keep placement bounds
    // and have the same vertex layout as the retained authored bytes.
    trimmed = trimmed.filter(|geometry| compatible_geometry(geometry, mesh));
    opaque = opaque.filter(|crown| compatible_geometry(&crown.geometry, mesh));
    if trimmed.is_none() && opaque.is_none() {
        return Ok(Vec::new());
    }
    let id = format!("veg-{}", blake3::Hash::from_bytes(key).to_hex());
    let mut product = Product {
        mesh: MeshAsset {
            id: id.clone(),
            key: format!("{PRODUCT_NAMESPACE}/{id}.mesh"),
            lods: Vec::new(),
            ..mesh.clone()
        },
        trimmed: trimmed.is_some(),
        opaque: None,
    };
    let opaque_level = if mesh.lods.len() > 1 || trimmed.is_some() {
        (mesh.lods.len() - 1).max(2)
    } else {
        1
    };
    let levels = mesh.lods.len().max(if opaque.is_some() {
        opaque_level + 1
    } else {
        2
    });
    let mut mesh_bytes = Vec::new();
    let mut texture_bytes = Vec::new();
    for level in 0..levels {
        let previous_error = product.mesh.lods.last().map_or(0., |lod| lod.error);
        let authored_error = mesh.lods.get(level).map_or(previous_error, |lod| lod.error);
        if level == 1
            && let Some(geometry) = trimmed.take()
        {
            product.mesh.lods.push(lod(&geometry, authored_error)?);
            write_geometry(&mut mesh_bytes, &geometry)?;
        } else if level == opaque_level
            && let Some(OpaqueCrown {
                geometry,
                color,
                error_m,
            }) = opaque.take()
        {
            let error = authored_error.max(previous_error).max(error_m);
            product.mesh.lods.push(lod(&geometry, error)?);
            write_geometry(&mut mesh_bytes, &geometry)?;
            let format = TextureFormat::BaseColorSrgb;
            let texture = TextureAsset {
                id: id.clone(),
                key: format!("{PRODUCT_NAMESPACE}/{id}.rgba8"),
                width: color.width(),
                height: color.height(),
                format,
            };
            let layout = texture
                .layout()
                .ok_or("invalid baked foliage atlas dimensions")?;
            texture::write_mips(&mut texture_bytes, color, layout, format)?;
            product.opaque = Some((level, texture));
        } else {
            let range = mesh.range(level).expect("retained authored LOD");
            product.mesh.lods.push(mundus_world::MeshLod {
                error: authored_error.max(previous_error),
                ..mesh.lods[level]
            });
            mesh_bytes.extend_from_slice(&payload[range.start as usize..range.end as usize]);
        }
    }
    product.mesh.validate()?;
    let header = serde_json::to_vec(&product)?;
    let mut bytes = Vec::new();
    bytes.extend(u32::try_from(header.len())?.to_le_bytes());
    bytes.extend(header);
    bytes.extend(mesh_bytes);
    bytes.extend(texture_bytes);
    Ok(bytes)
}

fn compatible_geometry(geometry: &MeshGeometry, mesh: &MeshAsset) -> bool {
    geometry.skin.is_none()
        && mesh.tangents == !geometry.tangents.is_empty()
        && geometry.validate(&mesh.bounds).is_ok()
}

fn read_body(vfs: &Vfs, key: &str, expected: ResourceFingerprint) -> io::Result<Vec<u8>> {
    let bytes = vfs
        .read_range_exact_measured(key, 0..expected.len, expected.len)?
        .bytes;
    if ResourceFingerprint::from_bytes(&bytes) != expected {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            format!("vegetation source changed while cooking: {key}"),
        ));
    }
    Ok(bytes)
}

fn stage_product(
    output: &Path,
    bytes: &[u8],
    prepared: &mut Prepared,
) -> Result<Product, Box<dyn Error>> {
    let (prefix, body) = bytes
        .split_first_chunk::<4>()
        .ok_or("missing vegetation LOD product header")?;
    let (header, body) = body
        .split_at_checked(u32::from_le_bytes(*prefix) as usize)
        .ok_or("short vegetation LOD product header")?;
    let header: Product = serde_json::from_slice(header)?;
    header.mesh.validate()?;
    let mesh_len = usize::try_from(
        header
            .mesh
            .byte_len()
            .ok_or("invalid vegetation mesh length")?,
    )?;
    let (mesh, texture) = body
        .split_at_checked(mesh_len)
        .ok_or("short vegetation mesh body")?;
    let expected_texture = header
        .opaque
        .as_ref()
        .and_then(|(_, texture)| texture.layout())
        .map_or(0, |layout| layout.byte_len());
    if texture.len() as u64 != expected_texture {
        return Err("invalid vegetation texture length".into());
    }
    let mut stage = |key: &str, bytes: &[u8]| -> io::Result<()> {
        staged_file(output, key)?.write_all(bytes)?;
        prepared
            .assets
            .push((key.to_owned(), ResourceFingerprint::from_bytes(bytes)));
        Ok(())
    };
    stage(&header.mesh.key, mesh)?;
    if let Some((_, asset)) = &header.opaque {
        stage(&asset.key, texture)?;
    }
    Ok(header)
}
