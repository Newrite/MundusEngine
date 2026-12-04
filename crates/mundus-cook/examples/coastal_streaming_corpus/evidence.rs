use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::path::Path;
use std::sync::Arc;

use mundus_cook::records::{authoring_world_view, cooked_world_view};
use mundus_cook::source_provenance::AuthoringProvenance;
use mundus_vfs::{Mount, ResourceFingerprint, Vfs};
use mundus_world::{
    BaseAlpha, BaseGeometry, LodCategories, MeshAsset, NativeWorld, Placement, PlacementPages,
    SpaceScene, TextureFormat, WORLD_INDEX_KEY, WorldIndex, WorldRepresentation,
};
use serde::Serialize;

use super::{Error, ROUTE_BAND_METERS, ROUTE_ZONES, Route, WORLD, assets::PREFIX};

pub fn verify(authoring_path: &Path, packed_path: &Path) -> Result<(), Error> {
    let authoring = Vfs::new(vec![Mount::loose(authoring_path)?]);
    let packed = Vfs::new(vec![Mount::packed(packed_path)?]);
    let source_header = Arc::new(WorldIndex::from_bytes(&authoring.read(WORLD_INDEX_KEY)?)?);
    let cooked_header = Arc::new(WorldIndex::from_bytes(&packed.read(WORLD_INDEX_KEY)?)?);
    let source_index = authoring_world_view(&authoring, &source_header)?;
    let index = cooked_world_view(&packed, &cooked_header)?;
    if index.id != WORLD
        || source_index.id != WORLD
        || source_index.representation != WorldRepresentation::Authoring
        || index.representation != WorldRepresentation::Cooked
        || source_index.meshes != index.meshes
        || source_index.textures != index.textures
        || source_index.record_bases != index.record_bases
        || source_index.catalog() != index.catalog()
    {
        return Err("packed resource descriptors differ from the Coastal authoring mount".into());
    }
    let source_keys = fingerprints(&authoring)?;
    let pack_keys = fingerprints(&packed)?;
    let vegetation = verify_vegetation(
        &authoring,
        &packed,
        &source_index,
        &index,
        &source_keys,
        &pack_keys,
    )?;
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
        validate_mesh_lods(mesh, &bytes)?;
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
    let source_space = source_index
        .space(WORLD)
        .ok_or("missing Coastal source space")?;
    let source_scene = SpaceScene::from_bytes(&authoring.read(&source_space.scene)?)?;
    source_index.check_scene(source_space, &source_scene)?;
    let usage = usage(&index, &placements, &source_scene.placements)?;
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
        "placements_blake3": placement_digest(&source_scene.placements)?.to_hex().as_str(),
        "generated": usage,
        "vegetation": vegetation,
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

#[derive(Default, Serialize)]
struct VegetationUsage {
    bases: usize,
    meshes: usize,
    textures: usize,
}

fn verify_vegetation(
    authoring: &Vfs,
    packed: &Vfs,
    source: &NativeWorld,
    cooked: &NativeWorld,
    source_keys: &Fingerprints,
    pack_keys: &Fingerprints,
) -> Result<VegetationUsage, Error> {
    let retained_keys = source
        .meshes
        .iter()
        .map(|mesh| &mesh.key)
        .chain(source.textures.iter().map(|texture| &texture.key));
    for key in retained_keys {
        if source_keys
            .get(key)
            .is_none_or(|source| pack_keys.get(key) != Some(source))
        {
            return Err(
                format!("original packed asset {key} differs from the authoring input").into(),
            );
        }
    }
    let variant_meshes = &cooked.meshes()[source.meshes.len()..];
    let variant_textures = &cooked.textures()[source.textures.len()..];
    if variant_meshes.is_empty()
        && variant_textures.is_empty()
        && source.bases() == cooked.render_bases()
    {
        return Ok(VegetationUsage::default());
    }

    let provenance = AuthoringProvenance::read(packed, u64::MAX)?;
    if provenance.record(WORLD_INDEX_KEY).as_ref() != source_keys.get(WORLD_INDEX_KEY) {
        return Err("vegetation source index differs from the ordinary cook provenance".into());
    }
    let derived: BTreeMap<_, _> = provenance.derived_assets().collect();
    let catalogue = mundus_cook::mesh::vegetation::CATALOG_KEY;
    let derived_keys = variant_meshes
        .iter()
        .map(|mesh| &mesh.key)
        .chain(variant_textures.iter().map(|texture| &texture.key));
    if derived.len() != variant_meshes.len() + variant_textures.len() + 1
        || !derived
            .get(catalogue)
            .is_some_and(|stamp| pack_keys.get(catalogue) == Some(stamp))
        || !derived_keys.into_iter().all(|key| {
            !source_keys.contains_key(key)
                && derived
                    .get(key.as_str())
                    .is_some_and(|stamp| pack_keys.get(key) == Some(stamp))
        })
    {
        return Err("vegetation payloads differ from the ordinary cook provenance".into());
    }

    let categories = LodCategories::read(source, |key| authoring.read(key))?
        .ok_or("vegetation variants have no authored LOD categories")?;
    let forest = categories
        .category("forest-tree")
        .ok_or("missing forest-tree LOD category")?;
    let cooked_categories = LodCategories::read(cooked, |key| packed.read(key))?
        .ok_or("packed vegetation variants have no LOD categories")?;
    if cooked_categories
        .category("forest-tree")
        .map(|category| category.base_ids())
        != Some(forest.base_ids())
    {
        return Err("packed forest-tree category differs from its authored base roster".into());
    }
    let source_meshes: HashMap<_, _> = source
        .meshes
        .iter()
        .map(|mesh| (mesh.id.as_str(), mesh))
        .collect();
    let variants: HashMap<_, _> = variant_meshes
        .iter()
        .map(|mesh| (mesh.id.as_str(), mesh))
        .collect();
    let texture_ids: HashSet<_> = variant_textures
        .iter()
        .map(|texture| texture.id.as_str())
        .collect();
    let mut used_textures = HashSet::new();
    let mut used_meshes = HashMap::new();
    let mut bases = 0;
    for (base, cooked_base) in source.bases().iter().zip(cooked.render_bases()) {
        if base == cooked_base {
            continue;
        }
        let (BaseGeometry::Mesh { mesh: original }, BaseGeometry::Mesh { mesh: variant }) =
            (&base.geometry, &cooked_base.geometry)
        else {
            return Err(format!("unexpected packed change to base {}", base.id).into());
        };
        let mut retained = cooked_base.clone();
        retained.geometry = base.geometry.clone();
        retained.lod_materials = base.lod_materials.clone();
        if retained != *base
            || !matches!(base.alpha, BaseAlpha::Mask { .. })
            || forest.base_ids().binary_search(&base.id).is_err()
            || !base.lod_materials.is_empty()
            || cooked_base.lod_materials.is_empty()
            || !variants.contains_key(variant.as_str())
        {
            return Err(format!("unexpected packed change to base {}", base.id).into());
        }
        if used_meshes
            .insert(variant.as_str(), original.as_str())
            .is_some_and(|id| id != original.as_str())
        {
            return Err(format!("vegetation mesh {variant} has conflicting source meshes").into());
        }
        for &level in cooked_base.lod_materials.keys() {
            let surface = cooked_base.material_at(level);
            for id in [
                surface.base_color_texture,
                surface.normal_texture,
                surface.metallic_roughness_texture,
            ]
            .into_iter()
            .flatten()
            {
                if texture_ids.contains(id) {
                    used_textures.insert(id);
                }
            }
        }
        bases += 1;
    }
    if used_meshes.len() != variants.len() || used_textures.len() != texture_ids.len() {
        return Err("vegetation contains an unreferenced mesh or texture".into());
    }
    for mesh in variant_meshes {
        let original = source_meshes[used_meshes[mesh.id.as_str()]];
        if mesh.bounds != original.bounds
            || mesh.tangents != original.tangents
            || mesh.skin != original.skin
            || mesh.lods[0] != original.lods[0]
        {
            return Err(format!(
                "vegetation mesh {} changed its source LOD0 descriptor",
                mesh.id
            )
            .into());
        }
        let bytes = read_derived(packed, &mesh.key, derived[mesh.key.as_str()])?;
        validate_mesh_lods(mesh, &bytes)?;
        let detail = authoring.read_range(
            &original.key,
            original.range(0).ok_or("missing source LOD0")?,
        )?;
        if !bytes.starts_with(&detail) {
            return Err(
                format!("vegetation mesh {} changed its source LOD0 bytes", mesh.id).into(),
            );
        }
    }
    for texture in variant_textures {
        let stamp = derived[texture.key.as_str()];
        let layout = texture
            .layout()
            .ok_or("invalid vegetation texture layout")?;
        if stamp.len != layout.byte_len() {
            return Err(format!("incorrect vegetation mip chain size for {}", texture.key).into());
        }
        read_derived(packed, &texture.key, stamp)?;
    }
    Ok(VegetationUsage {
        bases,
        meshes: variant_meshes.len(),
        textures: variant_textures.len(),
    })
}

fn read_derived(packed: &Vfs, key: &str, stamp: ResourceFingerprint) -> Result<Vec<u8>, Error> {
    let bytes = packed.read(key)?;
    if bytes.len() as u64 != stamp.len || blake3::hash(&bytes).as_bytes() != &stamp.digest {
        return Err(format!("packed vegetation payload {key} differs from its provenance").into());
    }
    Ok(bytes)
}

fn validate_mesh_lods(mesh: &MeshAsset, bytes: &[u8]) -> Result<(), Error> {
    if mesh.byte_len() != Some(bytes.len() as u64) {
        return Err(format!("incorrect mesh payload size for {}", mesh.key).into());
    }
    for level in 0..mesh.lods.len() {
        let range = mesh.range(level).ok_or("missing mesh LOD range")?;
        let geometry = bytes
            .get(usize::try_from(range.start)?..usize::try_from(range.end)?)
            .ok_or("mesh LOD range is outside of the packed body")?;
        mesh.decode_lod(level, geometry)?;
    }
    Ok(())
}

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

fn placement_digest(placements: &[Placement]) -> Result<blake3::Hash, Error> {
    let mut digest = blake3::Hasher::new();
    for placement in placements {
        serde_json::to_writer(&mut digest, placement)?;
        digest.update(b"\n");
    }
    Ok(digest.finalize())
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

fn usage(
    index: &NativeWorld,
    pages: &PlacementPages,
    placements: &[Placement],
) -> Result<PlacementUsage, Error> {
    let route = Route::new(
        *pages
            .terrain_layout()
            .ok_or("packed placement pages need a terrain layout")?,
    )?;
    let bases: HashMap<_, _> = index
        .bases()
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
    let mut remaining: HashMap<_, _> = placements
        .iter()
        .map(|row| (row.id.as_str(), row))
        .collect();
    if remaining.len() != placements.len() {
        return Err("authoring contains repeated placement IDs".into());
    }
    let mut generated_placements = 0;
    let mut occupied_pages = 0;
    for page in pages.pages() {
        occupied_pages += usize::from(
            page.bases
                .iter()
                .any(|base| bases.contains_key(base.as_str())),
        );
        for placement in pages.read_page(page.id)? {
            if remaining.remove(placement.id.as_str()) != Some(&placement) {
                return Err(
                    format!("missing, repeated or changed placement {}", placement.id).into(),
                );
            }
            let Some(base) = bases.get(placement.base.as_str()) else {
                continue;
            };
            generated_placements += 1;
            let BaseGeometry::Mesh { mesh } = &base.geometry else {
                return Err(format!("generated base {} has no mesh", base.id).into());
            };
            let base_color = base
                .base_color_texture
                .as_deref()
                .ok_or("generated base has no base-color texture")?;
            if !mesh.starts_with(PREFIX) {
                return Err(format!("generated base {} has mismatched resources", base.id).into());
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
    if !remaining.is_empty() {
        return Err(format!(
            "{} authored placements are missing from the packed pages",
            remaining.len()
        )
        .into());
    }
    Ok(PlacementUsage {
        placements: generated_placements,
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
