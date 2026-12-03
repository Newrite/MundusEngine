//! Native surface definitions and their projection into existing world consumers.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use mundus_records::{
    Lookup, RecordKey, RecordRef, RecordType, Registry, parse_schemas, storage::RecordStore,
};
use mundus_vfs::Vfs;
use serde::Deserialize;

use crate::{
    BaseAlpha, BaseGeometry, BaseObject, LodMaterial, TextureFormat, WorldIndex,
    records::validate_base_materials, valid_color, validate_id,
};

mod interning;
mod prepared;

use interning::MaterialInterner;
pub use interning::{PreparedMaterial, TextureVersion};

pub const MATERIAL_SCHEMA: &str = "mundus.native.material";
pub const BASE_OBJECT_SCHEMA: &str = "mundus.native.base-object";
pub const TEXTURE_SCHEMA: &str = "mundus.native.texture";

/// The renderer-owned schema for a complete surface in the V8 material model.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Material {
    pub color: [f32; 3],
    #[serde(default)]
    pub alpha: BaseAlpha,
    pub base_color_texture: Option<RecordRef<TextureExport>>,
    pub normal_texture: Option<RecordRef<TextureExport>>,
    pub metallic_roughness_texture: Option<RecordRef<TextureExport>>,
}

impl RecordType for Material {
    const SCHEMA: &'static str = MATERIAL_SCHEMA;
    const OWNER: Option<&'static str> = Some("mundus.core");
}

/// Stable companion address of a native V8 base and its authored bindings.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BaseObjectExport {
    pub world: String,
    pub legacy_id: String,
    material: Option<RecordRef<Material>>,
    #[serde(default)]
    tier_numbers: Vec<usize>,
    #[serde(default)]
    tier_materials: Vec<RecordRef<Material>>,
}

impl RecordType for BaseObjectExport {
    const SCHEMA: &'static str = BASE_OBJECT_SCHEMA;
    const OWNER: Option<&'static str> = Some("mundus.core");
}

impl BaseObjectExport {
    fn bindings(&self) -> impl Iterator<Item = (usize, &RecordKey)> + '_ {
        self.material
            .iter()
            .map(|material| (0, material.key()))
            .chain(
                self.tier_numbers
                    .iter()
                    .copied()
                    .zip(self.tier_materials.iter().map(RecordRef::key)),
            )
    }
}

/// Stable companion address of a native V8 texture descriptor.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextureExport {
    pub world: String,
    pub legacy_id: String,
}

impl RecordType for TextureExport {
    const SCHEMA: &'static str = TEXTURE_SCHEMA;
    const OWNER: Option<&'static str> = Some("mundus.core");
}

pub fn is_native_schema(id: &str) -> bool {
    matches!(id, MATERIAL_SCHEMA | BASE_OBJECT_SCHEMA | TEXTURE_SCHEMA)
}

/// Built-in schema source for migrating the first-slice single-package project.
/// Installed games receive these descriptions from the mounted Core MREC.
pub fn register(registry: &mut Registry) -> Result<(), String> {
    let owner = "mundus.core"
        .parse()
        .map_err(|error: mundus_records::Error| error.to_string())?;
    for schema in parse_schemas(
        &owner,
        include_str!("../../../data/portal-lab/schemas/core.kdl"),
    )
    .map_err(|error| error.to_string())?
    {
        registry
            .register(schema)
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

impl BaseObjectExport {
    fn validate(&self) -> Result<(), String> {
        validate_export_ids(&self.world, &self.legacy_id)?;
        if self.tier_numbers.len() != self.tier_materials.len() {
            return Err("tierNumbers and tierMaterials must have equal lengths".into());
        }
        let tiers: BTreeSet<_> = self.tier_numbers.iter().copied().collect();
        if tiers.len() != self.tier_numbers.len() || tiers.contains(&0) {
            return Err("tierNumbers must contain distinct nonzero tier numbers".into());
        }
        Ok(())
    }
}

fn validate_export_ids(world: &str, legacy_id: &str) -> Result<(), String> {
    validate_id(world)
        .and_then(|()| validate_id(legacy_id))
        .map_err(|error| error.to_string())
}

#[derive(Clone, Debug, PartialEq)]
struct BoundMaterial {
    key: RecordKey,
    recipe: Arc<PreparedMaterial>,
}

/// Ranked and checked surface inputs. A native base slot is local to the
/// canonical World V8 index. Bindings preserve their keys and share equal recipes.
#[derive(Debug, Default)]
pub struct SurfaceTable {
    bases: BTreeMap<usize, BTreeMap<usize, BoundMaterial>>,
    exported_bases: BTreeMap<RecordKey, usize>,
    texture_versions: BTreeMap<usize, TextureVersion>,
    fallback_texture_updates: BTreeMap<usize, TextureVersion>,
    fallback_changed_bases: BTreeSet<usize>,
    materials: Arc<MaterialInterner>,
}

impl PartialEq for SurfaceTable {
    fn eq(&self, other: &Self) -> bool {
        self.bases == other.bases && self.exported_bases == other.exported_bases
    }
}

impl SurfaceTable {
    pub fn has_base_exports(&self) -> bool {
        !self.exported_bases.is_empty()
    }

    pub fn build(
        world: &WorldIndex,
        store: &RecordStore,
        registry: &Registry,
        assets: &Vfs,
        previous: Option<&Self>,
    ) -> Result<Self, String> {
        let textures = texture_formats(world);
        let texture_slots: BTreeMap<_, _> = world
            .textures
            .iter()
            .enumerate()
            .map(|(slot, texture)| (texture.id.as_str(), slot))
            .collect();
        let mesh_by_id: BTreeMap<_, _> = world
            .meshes
            .iter()
            .map(|mesh| (mesh.id.as_str(), mesh))
            .collect();
        let base_slots: BTreeMap<_, _> = world
            .base_objects
            .iter()
            .enumerate()
            .map(|(slot, base)| (base.id.as_str(), slot))
            .collect();
        let mut table = Self {
            materials: previous.map_or_else(Arc::default, |table| table.materials.clone()),
            ..Self::default()
        };
        table.materials.prune();
        let mut claimed = BTreeSet::new();
        let mut materials = BTreeMap::new();
        for winner in store.snapshot().entries() {
            if winner.schema.as_str() != BASE_OBJECT_SCHEMA {
                continue;
            }
            let key = store
                .snapshot()
                .key(winner.key)
                .ok_or("invalid package slot for base export")?;
            if !matches!(store.snapshot().outcome(&key), Lookup::Found(_)) {
                continue;
            }
            let export: BaseObjectExport = store
                .read_typed(&key, registry)
                .map_err(|error| error.to_string())?
                .ok_or_else(|| format!("{key}: base export went missing"))?;
            export
                .validate()
                .map_err(|error| format!("{key}: {error}"))?;
            if export.world != world.id {
                return Err(format!(
                    "{key}: base export targets unknown world {}",
                    export.world
                ));
            }
            let slot = *base_slots.get(export.legacy_id.as_str()).ok_or_else(|| {
                format!(
                    "{key}: unknown base {} in {}",
                    export.legacy_id, export.world
                )
            })?;
            if !claimed.insert(slot) {
                return Err(format!(
                    "{key}: duplicate native export for base {}",
                    export.legacy_id
                ));
            }
            let mut bindings = BTreeMap::new();
            for (tier, material_key) in export.bindings() {
                let surface = match materials.entry(material_key.clone()) {
                    std::collections::btree_map::Entry::Occupied(entry) => Arc::clone(entry.get()),
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        let surface =
                            resolve_material(world, &textures, store, registry, material_key)?;
                        let versions = surface_texture_versions(&surface, |name| {
                            let slot = texture_slots[name];
                            match table.texture_versions.entry(slot) {
                                std::collections::btree_map::Entry::Occupied(entry) => {
                                    Ok(*entry.get())
                                }
                                std::collections::btree_map::Entry::Vacant(entry) => {
                                    Ok(*entry.insert(texture_version(world, assets, slot)?))
                                }
                            }
                        })?;
                        Arc::clone(entry.insert(table.materials.intern(PreparedMaterial {
                            surface,
                            textures: versions,
                        })))
                    }
                };
                bindings.insert(
                    tier,
                    BoundMaterial {
                        key: material_key.clone(),
                        recipe: surface,
                    },
                );
            }
            if !bindings.is_empty() {
                let effective = project_base(&world.base_objects[slot], &bindings);
                let mesh = match &effective.geometry {
                    BaseGeometry::Primitive { .. } => None,
                    BaseGeometry::Mesh { mesh } => mesh_by_id.get(mesh.as_str()).copied(),
                };
                validate_base_materials(&effective, mesh, &textures)
                    .map_err(|error| format!("{key}: {error}"))?;
                table.bases.insert(slot, bindings);
            }
            table.exported_bases.insert(key, slot);
        }
        if let Some(previous) = previous {
            table.check_fallback_textures(previous, world, assets, &texture_slots)?;
        }
        Ok(table)
    }

    fn check_fallback_textures(
        &mut self,
        previous: &Self,
        world: &WorldIndex,
        assets: &Vfs,
        texture_slots: &BTreeMap<&str, usize>,
    ) -> Result<(), String> {
        let retiring: BTreeMap<_, _> = previous
            .texture_versions()
            .filter(|(slot, _)| !self.texture_versions.contains_key(slot))
            .collect();
        if retiring.is_empty() {
            return Ok(());
        }
        let mut observed = BTreeMap::new();
        let mut updates = BTreeMap::new();
        let mut changed_bases = BTreeSet::new();
        for (&slot, bindings) in &previous.bases {
            let exposed = bindings
                .keys()
                .copied()
                .filter(|&tier| self.material_key(slot, tier).is_none());
            let effective = self.base(slot, world);
            for name in exposed.flat_map(|tier| {
                let fallback = effective.material_at(tier);
                [
                    fallback.base_color_texture,
                    fallback.normal_texture,
                    fallback.metallic_roughness_texture,
                ]
                .into_iter()
                .flatten()
            }) {
                let texture = texture_slots[name];
                let Some(&known) = retiring.get(&texture) else {
                    continue;
                };
                let observed = match observed.entry(texture) {
                    std::collections::btree_map::Entry::Occupied(entry) => *entry.get(),
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        *entry.insert(texture_version(world, assets, texture)?)
                    }
                };
                if observed != known {
                    updates.insert(texture, observed);
                    changed_bases.insert(slot);
                }
            }
        }
        self.fallback_texture_updates = updates;
        self.fallback_changed_bases = changed_bases;
        Ok(())
    }

    /// The explicit record binding for a base/tier, if the tier has one.
    pub fn material_key(&self, base: usize, tier: usize) -> Option<&RecordKey> {
        Some(&self.bases.get(&base)?.get(&tier)?.key)
    }

    pub fn prepared_material(&self, base: usize, tier: usize) -> Option<&Arc<PreparedMaterial>> {
        Some(&self.bases.get(&base)?.get(&tier)?.recipe)
    }

    pub fn texture_versions(&self) -> impl Iterator<Item = (usize, TextureVersion)> + '_ {
        self.texture_versions
            .iter()
            .map(|(&slot, &version)| (slot, version))
    }

    /// Dependencies for preview publication, including changed backing whose
    /// last Records binding just reverted to an inline surface.
    pub fn preview_texture_versions(&self) -> impl Iterator<Item = (usize, TextureVersion)> + '_ {
        self.texture_versions().chain(
            self.fallback_texture_updates
                .iter()
                .map(|(&slot, &version)| (slot, version)),
        )
    }

    /// Resolve a checked native export without admitting its placements or assets.
    pub fn base_slot(&self, key: &RecordKey) -> Option<usize> {
        self.exported_bases.get(key).copied()
    }

    /// Borrow an unchanged definition, or project a single base into an existing
    /// native reader. Callers must pass the canonical world for this table.
    pub fn base<'a>(&'a self, slot: usize, world: &'a WorldIndex) -> Cow<'a, BaseObject> {
        let authored = &world.base_objects[slot];
        self.bases.get(&slot).map_or_else(
            || Cow::Borrowed(authored),
            |bindings| Cow::Owned(project_base(authored, bindings)),
        )
    }

    /// Feed existing native compilers an effective view. The placement authority
    /// keeps its original WorldIndex Arc and never receives this projection.
    pub fn project_world(&self, canonical: &Arc<WorldIndex>) -> Arc<WorldIndex> {
        if self.bases.is_empty() {
            return Arc::clone(canonical);
        }
        let mut projected = (**canonical).clone();
        for (&slot, bindings) in &self.bases {
            projected.base_objects[slot] = project_base(&canonical.base_objects[slot], bindings);
        }
        Arc::new(projected)
    }

    /// Compare only bases which have a companion binding in either table.
    pub fn changed_base_slots(&self, next: &Self, canonical: &WorldIndex) -> BTreeSet<usize> {
        self.bases
            .keys()
            .chain(next.bases.keys())
            .copied()
            .filter(|&slot| {
                next.fallback_changed_bases.contains(&slot)
                    || self.base(slot, canonical) != next.base(slot, canonical)
                    || self
                        .bases
                        .get(&slot)
                        .into_iter()
                        .flatten()
                        .any(|(&tier, material)| {
                            next.prepared_material(slot, tier)
                                .is_some_and(|next_recipe| {
                                    material.recipe.textures != next_recipe.textures
                                })
                        })
            })
            .collect()
    }

    pub fn dependent_texture_slots(&self) -> impl Iterator<Item = usize> + '_ {
        self.texture_versions.keys().copied()
    }
}

pub fn texture_version(
    world: &WorldIndex,
    assets: &Vfs,
    slot: usize,
) -> Result<TextureVersion, String> {
    let texture = world.textures.get(slot).ok_or("unknown texture slot")?;
    let len = texture.layout().ok_or("invalid texture layout")?.byte_len();
    let version = assets
        .resource_fingerprint(&texture.key, len)
        .map_err(|error| format!("{}: {error}", texture.key))?
        .fingerprint;
    if version.len != len {
        return Err(format!(
            "{} has incorrect texture payload length",
            texture.key
        ));
    }
    Ok(version.into())
}

fn surface_texture_versions(
    surface: &LodMaterial,
    mut lookup: impl FnMut(&str) -> Result<TextureVersion, String>,
) -> Result<[Option<TextureVersion>; 3], String> {
    let [base, normal, mr] = [
        surface.base_color_texture.as_deref(),
        surface.normal_texture.as_deref(),
        surface.metallic_roughness_texture.as_deref(),
    ];
    Ok([
        base.map(&mut lookup).transpose()?,
        normal.map(&mut lookup).transpose()?,
        mr.map(lookup).transpose()?,
    ])
}

fn texture_formats(world: &WorldIndex) -> BTreeMap<&str, TextureFormat> {
    world
        .textures
        .iter()
        .map(|texture| (texture.id.as_str(), texture.format))
        .collect()
}

fn project_base(base: &BaseObject, bindings: &BTreeMap<usize, BoundMaterial>) -> BaseObject {
    let mut result = base.clone();
    for (&level, material) in bindings {
        let surface = material.recipe.surface();
        if level == 0 {
            result.color = surface.color;
            result.alpha = surface.alpha;
            result.base_color_texture = surface.base_color_texture.clone();
            result.normal_texture = surface.normal_texture.clone();
            result.metallic_roughness_texture = surface.metallic_roughness_texture.clone();
        } else {
            result.lod_materials.insert(level, surface.clone());
        }
    }
    result
}

fn resolve_material(
    world: &WorldIndex,
    textures: &BTreeMap<&str, TextureFormat>,
    store: &RecordStore,
    registry: &Registry,
    key: &RecordKey,
) -> Result<LodMaterial, String> {
    let material: Material = store
        .read_typed(key, registry)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("{key}: required material is missing"))?;
    if !valid_color(material.color) || !material.alpha.is_valid() {
        return Err(format!("{key}: invalid material color or alpha"));
    }
    let texture = |link: Option<RecordRef<TextureExport>>, role: TextureFormat| {
        let Some(link) = link else {
            return Ok::<_, String>(None);
        };
        let target = link.key();
        let asset: TextureExport = store
            .read_typed(target, registry)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("{key}: required texture {target} is missing"))?;
        validate_export_ids(&asset.world, &asset.legacy_id)
            .map_err(|error| format!("{target}: {error}"))?;
        if asset.world != world.id || textures.get(asset.legacy_id.as_str()) != Some(&role) {
            return Err(format!(
                "{key}: {target} ({} in {}) is not a {role:?} texture in {}",
                asset.legacy_id, asset.world, world.id
            ));
        }
        Ok(Some(asset.legacy_id))
    };
    Ok(LodMaterial {
        color: material.color,
        alpha: material.alpha,
        base_color_texture: texture(material.base_color_texture, TextureFormat::BaseColorSrgb)?,
        normal_texture: texture(material.normal_texture, TextureFormat::NormalXy)?,
        metallic_roughness_texture: texture(
            material.metallic_roughness_texture,
            TextureFormat::MetallicRoughness,
        )?,
    })
}
