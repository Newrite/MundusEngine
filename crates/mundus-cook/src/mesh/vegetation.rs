//! Prepare color LODs for classified, rigid foliage from effective source assets.

use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::io::{self, Write};
use std::{path::Path, sync::Arc};

use mundus_vfs::{ResourceFingerprint, Vfs};
use mundus_world::{
    BaseAlpha, BaseGeometry, LodCategories, MeshAsset, MeshGeometry, NativeWorld, TextureAsset,
    TextureFormat, WorldError,
};
use serde::{Deserialize, Serialize};

use crate::cache::ProductCache;
use crate::{staged_file, texture};

use super::vegetation_geometry::{self, FoliageTexture, OpaqueCrown};
use super::{lod, write_geometry};

mod sources;
pub use sources::CATALOG_KEY;

const CATEGORY: &str = "forest-tree";
const PRODUCT_NAMESPACE: &str = "vegetation-lods";

#[derive(Debug, Default)]
pub struct Prepared {
    pub bases: usize,
    pub trimmed: usize,
    pub opaque: usize,
    pub assets: Vec<(String, ResourceFingerprint)>,
}

/// Identity of one world's current foliage preparation inputs. Binding aliases
/// and unrelated definitions do not change the immutable publication path.
pub fn selection_key(source: &Vfs, world: &NativeWorld) -> Result<[u8; 32], Box<dyn Error>> {
    let mut keys = selected_inputs(source, world)?
        .into_iter()
        .map(|(input, _)| input.fingerprints(source)?.key(&input).map_err(Into::into))
        .collect::<Result<Vec<_>, Box<dyn Error>>>()?;
    keys.sort_unstable();
    keys.dedup();
    let mut hash = blake3::Hasher::new_derive_key("mundus.vegetation.selection/v2");
    hash.update(world.id.as_bytes()).update(b"\0");
    for key in keys {
        hash.update(&key);
    }
    Ok(*hash.finalize().as_bytes())
}

/// Stage foliage variants alongside a checked catalogue, leaving the authored
/// world and LOD categories untouched. Publish only after all writes succeed.
pub fn prepare(
    source: &Vfs,
    world: &NativeWorld,
    output: &Path,
    mut cache: Option<&mut ProductCache>,
) -> Result<Prepared, Box<dyn Error>> {
    let mut prepared = Prepared::default();
    let mut groups = Vec::new();
    for (input, bases) in selected_inputs(source, world)? {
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
        let product = if product.is_empty() {
            None
        } else {
            let receipt = stage_product(output, &product, &mut prepared)?;
            prepared.bases += bases.len();
            prepared.trimmed += usize::from(receipt.trimmed);
            prepared.opaque += usize::from(receipt.opaque.is_some());
            Some(receipt)
        };
        groups.push(sources::Group {
            key,
            base_ids: bases
                .into_iter()
                .map(|slot| world.bases()[slot].id.clone())
                .collect(),
            product,
        });
    }
    if !groups.is_empty() {
        let fingerprint = sources::stage(output, &world.id, groups)?;
        prepared.assets.push((CATALOG_KEY.into(), fingerprint));
    }
    Ok(prepared)
}

/// `None` requests preparation for changed inputs or missing products. A ready
/// empty selection keeps the original native view.
pub fn open(
    source: &Vfs,
    world: &Arc<NativeWorld>,
) -> Result<Option<Arc<NativeWorld>>, Box<dyn Error>> {
    open_with_products(source, source, world)
}

/// Open a private publication against authored inputs without giving the
/// publication authority over selection, source meshes or source textures.
pub fn open_with_products(
    source: &Vfs,
    products: &Vfs,
    world: &Arc<NativeWorld>,
) -> Result<Option<Arc<NativeWorld>>, Box<dyn Error>> {
    let selection = selected_inputs(source, world)?;
    if selection.is_empty() {
        return Ok(Some(if std::ptr::eq(world.bases(), world.render_bases()) {
            world.clone()
        } else {
            Arc::new(world.with_render_variants(Vec::new())?)
        }));
    }
    let Some(mut catalogue) = sources::read(products, &world.id)? else {
        return Ok(None);
    };
    let mut variants = Vec::new();
    for (input, bases) in selection {
        let key = input.fingerprints(source)?.key(&input)?;
        let Some(group) = catalogue.remove(&key) else {
            return Ok(None);
        };
        if let Some(receipt) = group.product {
            if !receipt.current(products, &input, key)? {
                return Ok(None);
            }
            variants.push(mundus_world::RenderVariant {
                bases,
                mesh: receipt.mesh,
                trimmed: receipt.trimmed,
                opaque: receipt.opaque,
            });
        }
    }
    if variants.is_empty() {
        return Ok(Some(world.clone()));
    }
    Ok(Some(Arc::new(world.with_render_variants(variants)?)))
}

fn selected_inputs<'a>(
    source: &Vfs,
    world: &'a NativeWorld,
) -> Result<Vec<(Inputs<'a>, Vec<usize>)>, Box<dyn Error>> {
    let Some(categories) = LodCategories::read(world, |key| source.read(key))? else {
        return Ok(Vec::new());
    };
    let Some(category) = categories.category(CATEGORY) else {
        return Ok(Vec::new());
    };
    Ok(source_groups(world, category.mesh_slots())
        .into_iter()
        .map(|((mesh, texture, cutoff, allow_opaque), bases)| {
            (
                Inputs {
                    mesh: &world.header().meshes[mesh],
                    texture: &world.header().textures[texture],
                    cutoff: f32::from_bits(cutoff),
                    allow_opaque,
                },
                bases,
            )
        })
        .collect())
}

// Different cutoffs or textures sharing a source mesh may produce different
// geometry, while aliases of the same clipping inputs need only one payload.
type SourceGroups = BTreeMap<(usize, usize, u32, bool), Vec<usize>>;

fn source_groups(world: &NativeWorld, forest_slots: &[usize]) -> SourceGroups {
    let header = world.header();
    let meshes: HashMap<_, _> = forest_slots
        .iter()
        .copied()
        .filter_map(|slot| {
            header
                .meshes
                .get(slot)
                .filter(|mesh| mesh.skin.is_none())
                .map(|mesh| (mesh.id.as_str(), slot))
        })
        .collect();
    let textures: HashMap<_, _> = header
        .textures
        .iter()
        .enumerate()
        .map(|(slot, texture)| (texture.id.as_str(), slot))
        .collect();
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for (slot, base) in world.bases().iter().enumerate() {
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
) -> Result<sources::ProductReceipt, Box<dyn Error>> {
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
    let mut stage = |key: &str, bytes: &[u8]| -> io::Result<ResourceFingerprint> {
        staged_file(output, key)?.write_all(bytes)?;
        let fingerprint = ResourceFingerprint::from_bytes(bytes);
        prepared.assets.push((key.to_owned(), fingerprint));
        Ok(fingerprint)
    };
    let mesh = stage(&header.mesh.key, mesh)?;
    let texture = header
        .opaque
        .as_ref()
        .map(|(_, asset)| stage(&asset.key, texture))
        .transpose()?;
    Ok(sources::ProductReceipt::new(header, mesh, texture))
}
