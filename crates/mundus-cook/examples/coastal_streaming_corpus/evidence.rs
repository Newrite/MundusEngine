use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::path::Path;
use std::sync::Arc;

use mundus_vfs::{Mount, ResourceFingerprint, Vfs};
use mundus_world::{
    BaseAlpha, BaseGeometry, PlacementPages, TextureFormat, WORLD_INDEX_KEY, WorldIndex,
    WorldRepresentation,
};
use serde::Serialize;

use super::{Error, ROUTE_BAND_METERS, ROUTE_ZONES, Route, WORLD, assets::PREFIX};

pub fn verify(authoring_path: &Path, packed_path: &Path) -> Result<(), Error> {
    let authoring = Vfs::new(vec![Mount::loose(authoring_path)?]);
    let packed = Vfs::new(vec![Mount::packed(packed_path)?]);
    let source_index = WorldIndex::from_bytes(&authoring.read(WORLD_INDEX_KEY)?)?;
    let index = Arc::new(WorldIndex::from_bytes(&packed.read(WORLD_INDEX_KEY)?)?);
    if index.id != WORLD
        || source_index.id != WORLD
        || source_index.representation != WorldRepresentation::Authoring
        || index.representation != WorldRepresentation::Cooked
        || source_index.meshes != index.meshes
        || source_index.textures != index.textures
        || source_index.base_objects != index.base_objects
    {
        return Err("packed resource descriptors differ from the Coastal authoring mount".into());
    }
    let source_keys = fingerprints(&authoring)?;
    let pack_keys = fingerprints(&packed)?;
    let mut meshes = ResourceStats::default();
    let mut textures = ResourceStats::default();
    let mut vertex_counts = BTreeMap::new();
    let mut tangent_meshes = 0usize;
    let mut resolutions = BTreeMap::new();
    let mut formats = BTreeMap::new();
    for mesh in index
        .meshes
        .iter()
        .filter(|mesh| mesh.id.starts_with(PREFIX))
    {
        let bytes = packed.read(&mesh.key)?;
        meshes.observe(&mesh.key, &bytes, &source_keys, &pack_keys, mesh.lods.len())?;
        for level in 0..mesh.lods.len() {
            let range = mesh.range(level).ok_or("missing authored mesh range")?;
            let geometry = bytes
                .get(usize::try_from(range.start)?..usize::try_from(range.end)?)
                .ok_or("mesh LOD range is outside of the packed body")?;
            mesh.decode_lod(level, geometry)?;
        }
        tangent_meshes += usize::from(mesh.tangents);
        *vertex_counts.entry(mesh.lods[0].vertices).or_insert(0u32) += 1;
    }
    for texture in index
        .textures
        .iter()
        .filter(|texture| texture.id.starts_with(PREFIX))
    {
        let layout = texture.layout().ok_or("invalid texture layout")?;
        let bytes = packed.read(&texture.key)?;
        if bytes.len() as u64 != layout.byte_len() {
            return Err(format!("incorrect mip chain size for {}", texture.key).into());
        }
        textures.observe(
            &texture.key,
            &bytes,
            &source_keys,
            &pack_keys,
            layout.mip_count() as usize,
        )?;
        *resolutions
            .entry(format!("{}x{}", texture.width, texture.height))
            .or_insert(0u32) += 1;
        let format = match texture.format {
            TextureFormat::BaseColorSrgb => "base_color_srgb",
            TextureFormat::NormalXy => "normal_xy",
            TextureFormat::MetallicRoughness => "metallic_roughness",
        };
        *formats.entry(format).or_insert(0u32) += 1;
    }
    if meshes.payloads.is_empty() || textures.payloads.is_empty() {
        return Err("pack contains no generated mesh or texture payloads".into());
    }

    let placements = PlacementPages::read(&packed, Arc::clone(&index), WORLD)?;
    let usage = usage(&index, &placements)?;
    if usage.meshes != meshes.payloads.len() || usage.textures != textures.payloads.len() {
        return Err("some generated resources have no packed placements".into());
    }
    let mut catalog = blake3::Hasher::new();
    catalog.update_reader(File::open(packed_path.join("active.idx"))?)?;
    let report = serde_json::json!({
        "authoring_manifest_blake3": manifest_digest(&source_keys).to_hex().as_str(),
        "pack_manifest_blake3": manifest_digest(&pack_keys).to_hex().as_str(),
        "active_catalog_blake3": catalog.finalize().to_hex().as_str(),
        "authoring_key_count": source_keys.len(),
        "pack_key_count": pack_keys.len(),
        "packed_total_placements": placements.placement_count(),
        "generated": usage,
        "mesh_payload_bytes": meshes.bytes,
        "mesh_detail_vertex_counts": vertex_counts,
        "mesh_lod_counts": meshes.level_counts,
        "meshes_with_tangents": tangent_meshes,
        "texture_payload_bytes": textures.bytes,
        "texture_resolutions": resolutions,
        "texture_mip_counts": textures.level_counts,
        "texture_formats": formats,
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

type Fingerprints = BTreeMap<String, ResourceFingerprint>;

fn fingerprints(vfs: &Vfs) -> Result<Fingerprints, Error> {
    vfs.keys()?
        .into_iter()
        .map(|key| {
            let fingerprint = vfs.resource_fingerprint(&key, u64::MAX)?.fingerprint;
            Ok((key, fingerprint))
        })
        .collect()
}

fn manifest_digest(fingerprints: &Fingerprints) -> blake3::Hash {
    let mut hash = blake3::Hasher::new();
    for (key, fingerprint) in fingerprints {
        hash.update(&(key.len() as u64).to_le_bytes());
        hash.update(key.as_bytes());
        hash.update(&fingerprint.len.to_le_bytes());
        hash.update(&fingerprint.digest);
    }
    hash.finalize()
}

#[derive(Default)]
struct ResourceStats {
    payloads: HashSet<blake3::Hash>,
    bytes: u64,
    level_counts: BTreeMap<usize, u32>,
}

impl ResourceStats {
    fn observe(
        &mut self,
        key: &str,
        bytes: &[u8],
        source: &Fingerprints,
        packed: &Fingerprints,
        levels: usize,
    ) -> Result<(), Error> {
        let digest = blake3::hash(bytes);
        let fingerprint = ResourceFingerprint {
            len: bytes.len() as u64,
            digest: *digest.as_bytes(),
        };
        if source.get(key) != Some(&fingerprint) || packed.get(key) != Some(&fingerprint) {
            return Err(format!(
                "packed payload for {key} differs from the ordinary converter output"
            )
            .into());
        }
        if !self.payloads.insert(digest) {
            return Err(format!("generated resource {key} repeats an existing payload").into());
        }
        self.bytes += fingerprint.len;
        *self.level_counts.entry(levels).or_default() += 1;
        Ok(())
    }
}

#[derive(Serialize)]
struct PlacementUsage {
    placements: usize,
    placement_pages: usize,
    meshes: usize,
    textures: usize,
    shared_meshes: usize,
    shared_textures: usize,
    alpha_modes: BTreeMap<&'static str, u32>,
    material_slot_placements: BTreeMap<&'static str, u32>,
    route: Route,
    corridor_half_width_meters: f32,
    corridor_placements: usize,
    corridor_meshes: usize,
    corridor_textures: usize,
    corridor_material_slot_placements: BTreeMap<&'static str, u32>,
    corridor_placements_by_zone: [u32; ROUTE_ZONES as usize],
}

fn usage(index: &WorldIndex, pages: &PlacementPages) -> Result<PlacementUsage, Error> {
    let route = Route::new(
        *pages
            .terrain_layout()
            .ok_or("packed placement pages need a terrain layout")?,
    )?;
    let bases: HashMap<_, _> = index
        .base_objects
        .iter()
        .filter(|base| base.id.starts_with(PREFIX))
        .map(|base| (base.id.as_str(), base))
        .collect();
    let mut meshes = HashMap::new();
    let mut textures = HashMap::new();
    let mut alpha_modes = BTreeMap::new();
    let mut material_slots = BTreeMap::new();
    let mut corridor_meshes = BTreeSet::new();
    let mut corridor_textures = BTreeSet::new();
    let mut corridor_material_slots = BTreeMap::new();
    let mut zones = [0u32; ROUTE_ZONES as usize];
    let mut ids = HashSet::new();
    let mut occupied_pages = 0;
    for page in pages.pages().iter().filter(|page| {
        page.bases
            .iter()
            .any(|base| bases.contains_key(base.as_str()))
    }) {
        occupied_pages += 1;
        for placement in pages.read_page(page.id)? {
            let Some(base) = bases.get(placement.base.as_str()) else {
                continue;
            };
            let BaseGeometry::Mesh { mesh } = &base.geometry else {
                return Err(format!("generated base {} has no mesh", base.id).into());
            };
            let base_color = base
                .base_color_texture
                .as_deref()
                .ok_or("generated base has no base-color texture")?;
            if !mesh.starts_with(PREFIX) || !ids.insert(placement.id) {
                return Err(format!(
                    "generated base {} has mismatched resources or repeated placements",
                    base.id
                )
                .into());
            }
            *meshes.entry(mesh.as_str()).or_insert(0u32) += 1;
            let zone = route.zone(placement.pose.translation);
            for (slot, texture) in [
                ("base_color", Some(base_color)),
                ("normal", base.normal_texture.as_deref()),
                (
                    "metallic_roughness",
                    base.metallic_roughness_texture.as_deref(),
                ),
            ] {
                let Some(texture) = texture else { continue };
                if !texture.starts_with(PREFIX) {
                    return Err(format!(
                        "generated base {} has an unexpected {slot} texture",
                        base.id
                    )
                    .into());
                }
                *textures.entry(texture).or_insert(0u32) += 1;
                *material_slots.entry(slot).or_insert(0u32) += 1;
                if zone.is_some() {
                    corridor_textures.insert(texture);
                    *corridor_material_slots.entry(slot).or_insert(0u32) += 1;
                }
            }
            let alpha_mode = match base.alpha {
                BaseAlpha::Opaque {} => "opaque",
                BaseAlpha::Mask { .. } => "mask",
                BaseAlpha::Blend { .. } => "blend",
            };
            *alpha_modes.entry(alpha_mode).or_insert(0) += 1;
            if let Some(zone) = zone {
                corridor_meshes.insert(mesh.as_str());
                zones[zone] += 1;
            }
        }
    }
    Ok(PlacementUsage {
        placements: ids.len(),
        placement_pages: occupied_pages,
        meshes: meshes.len(),
        textures: textures.len(),
        shared_meshes: meshes.values().filter(|&&uses| uses > 1).count(),
        shared_textures: textures.values().filter(|&&uses| uses > 1).count(),
        alpha_modes,
        material_slot_placements: material_slots,
        route,
        corridor_half_width_meters: ROUTE_BAND_METERS,
        corridor_placements: zones.into_iter().map(|count| count as usize).sum(),
        corridor_meshes: corridor_meshes.len(),
        corridor_textures: corridor_textures.len(),
        corridor_material_slot_placements: corridor_material_slots,
        corridor_placements_by_zone: zones,
    })
}
