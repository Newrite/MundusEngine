//! Checked native definitions and prepared geometry and surface bindings.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use mundus_records::{RecordKey, Registry, parse_schemas, storage::RecordStore};
use mundus_vfs::{ResourceFingerprint, Vfs};
use serde::{Deserialize, Serialize};

use crate::{
    BaseGeometry, BaseObject, Bounds, Primitive, RecordBase, WorldIndex,
    records::validate_base_materials,
};

pub mod authoring;
mod inputs;
mod interning;
mod prepared;
mod projections;
mod resources;
pub mod spatial;

pub use inputs::CatalogInputs;
use inputs::LayoutProofs;
use interning::MaterialInterner;
pub use interning::{PreparedMaterial, TextureVersion};
pub use projections::{Material, ObjectDefinition, ObjectGeometry, Texture};
pub use resources::{
    ImageSource, ModelSource, PreparedModel, PreparedModelSlot, ResourceBindings,
    ResourceDefinitions, resource_definitions,
};

pub const MATERIAL_SCHEMA: &str = "mundus.native.material";
pub const BASE_OBJECT_SCHEMA: &str = "mundus.native.base-object";
pub const TEXTURE_SCHEMA: &str = "mundus.native.texture";
pub const IMAGE_SCHEMA: &str = "mundus.native.image";
pub const MODEL_SCHEMA: &str = "mundus.native.model";
pub const TERRAIN_SCHEMA: &str = "mundus.native.terrain";
pub const TERRAIN_LAYER_SCHEMA: &str = "mundus.native.terrain-layer";

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
enum SurfaceKey {
    Material(RecordKey),
    Model(RecordKey, Option<String>),
    Object(RecordKey, Option<String>),
}

impl SurfaceKey {
    fn record_key(&self) -> &RecordKey {
        match self {
            Self::Material(key) | Self::Model(key, _) | Self::Object(key, _) => key,
        }
    }
}

pub fn is_native_schema(id: &str) -> bool {
    matches!(
        id,
        MATERIAL_SCHEMA
            | BASE_OBJECT_SCHEMA
            | TEXTURE_SCHEMA
            | IMAGE_SCHEMA
            | MODEL_SCHEMA
            | TERRAIN_SCHEMA
            | TERRAIN_LAYER_SCHEMA
            | spatial::WORLD_SCHEMA
            | spatial::SPACE_SCHEMA
            | spatial::ENVIRONMENT_SCHEMA
            | spatial::PORTAL_SCHEMA
    )
}

/// Built-in native schema source for cooking loose content and fixtures.
/// Installed profiles get the descriptors from the mounted Core MREC.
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

#[derive(Clone, Debug, PartialEq)]
struct BoundMaterial {
    key: SurfaceKey,
    recipe: Arc<PreparedMaterial>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
enum PreparedGeometry {
    Mesh(u32),
    Primitive(Primitive),
}

impl PreparedGeometry {
    fn mesh_slot(self) -> Option<usize> {
        match self {
            Self::Mesh(slot) => Some(slot as usize),
            Self::Primitive(_) => None,
        }
    }

    fn project(self, world: &WorldIndex) -> Result<BaseGeometry, String> {
        match self {
            Self::Mesh(slot) => {
                let mesh = world
                    .meshes
                    .get(slot as usize)
                    .ok_or("invalid prepared mesh slot")?;
                Ok(BaseGeometry::Mesh {
                    mesh: mesh.id.clone(),
                })
            }
            Self::Primitive(primitive) if primitive.is_valid() => {
                Ok(BaseGeometry::Primitive { primitive })
            }
            Self::Primitive(_) => Err("primitive dimensions must be finite and positive".into()),
        }
    }
}

#[derive(Debug, PartialEq)]
struct PreparedPart {
    name: Option<String>,
    geometry: PreparedGeometry,
    material: BoundMaterial,
}

#[derive(Debug, PartialEq)]
struct PreparedObject {
    parts: Vec<PreparedPart>,
    tiers: BTreeMap<usize, BoundMaterial>,
}

impl PreparedObject {
    fn project_part(
        &self,
        part: &PreparedPart,
        world: &WorldIndex,
        binding: &RecordBase,
    ) -> Result<BaseObject, String> {
        let surface = part.material.recipe.surface();
        Ok(BaseObject {
            id: binding.id.clone(),
            geometry: part.geometry.project(world)?,
            color: surface.color,
            alpha: surface.alpha,
            base_color_texture: surface.base_color_texture.clone(),
            normal_texture: surface.normal_texture.clone(),
            metallic_roughness_texture: surface.metallic_roughness_texture.clone(),
            lod_materials: self
                .tiers
                .iter()
                .map(|(&tier, material)| (tier, material.recipe.surface().clone()))
                .collect(),
            origin: binding.origin.clone(),
        })
    }

    fn binding(&self, part: usize, tier: usize) -> Option<&BoundMaterial> {
        if tier == 0 {
            Some(&self.parts.get(part)?.material)
        } else {
            self.tiers.get(&tier)
        }
    }

    fn project(
        &self,
        world: &WorldIndex,
        binding: &RecordBase,
    ) -> Result<(BaseObject, Option<Box<[BaseObject]>>), String> {
        let first = self
            .parts
            .first()
            .ok_or("prepared object has no draw parts")?;
        if self.parts.iter().any(|part| {
            part.name
                .as_deref()
                .map_or(self.parts.len() > 1, |name| name.trim().is_empty())
        }) || self
            .parts
            .windows(2)
            .any(|pair| pair[0].name >= pair[1].name)
        {
            return Err("prepared object requires nonempty, ordered, unique named slots".into());
        }
        let mut base = self.project_part(first, world, binding)?;
        if self.parts.len() == 1 {
            return Ok((base, None));
        }
        let mut meshes = Vec::with_capacity(self.parts.len());
        let mut bounds = None;
        let mut draws = Vec::with_capacity(self.parts.len());
        draws.push(base.clone());
        for (index, part) in self.parts.iter().enumerate() {
            let mesh = part
                .geometry
                .mesh_slot()
                .and_then(|slot| world.meshes.get(slot))
                .ok_or("multipart object requires mesh geometry")?;
            bounds = Some(bounds.map_or(mesh.bounds, |bounds: Bounds| bounds.union(mesh.bounds)));
            meshes.push(mesh.id.clone());
            if index != 0 {
                draws.push(self.project_part(part, world, binding)?);
            }
        }
        base.geometry = BaseGeometry::MeshParts {
            meshes,
            bounds: bounds.expect("nonempty mesh parts have bounds"),
        };
        Ok((base, Some(draws.into_boxed_slice())))
    }
}

/// Checked stock definitions in the canonical world binding order. Aliases
/// retain distinct names and origins while sharing checked definition data.
#[derive(Debug, Default)]
pub struct NativeCatalog {
    definitions: BTreeMap<RecordKey, Arc<PreparedObject>>,
    record_slots: BTreeMap<RecordKey, Vec<usize>>,
    base_definitions: Vec<Arc<PreparedObject>>,
    bases: Vec<BaseObject>,
    multipart_draws: Vec<Option<Box<[BaseObject]>>>,
    texture_versions: BTreeMap<usize, TextureVersion>,
    mesh_versions: BTreeMap<usize, ResourceFingerprint>,
    layouts: LayoutProofs,
    materials: Arc<MaterialInterner>,
    terrain_materials: BTreeMap<RecordKey, BoundMaterial>,
}

impl PartialEq for NativeCatalog {
    fn eq(&self, other: &Self) -> bool {
        self.bases == other.bases
            && self.definitions == other.definitions
            && self.record_slots == other.record_slots
            && self.texture_versions == other.texture_versions
            && self.mesh_versions == other.mesh_versions
            && self.layouts == other.layouts
            && self.terrain_materials == other.terrain_materials
    }
}

impl NativeCatalog {
    pub fn build(
        world: &WorldIndex,
        store: &RecordStore,
        assets: &Vfs,
        previous: Option<&Self>,
    ) -> Result<Self, String> {
        CatalogInputs::resolve(world, store)?.build(assets, previous)
    }

    fn from_inputs(
        inputs: &CatalogInputs<'_>,
        assets: &Vfs,
        previous: Option<&Self>,
    ) -> Result<Self, String> {
        let world = inputs.world;
        let mut catalog = Self {
            materials: previous.map_or_else(Arc::default, |table| table.materials.clone()),
            ..Self::default()
        };
        catalog.materials.prune();
        for (&slot, &source) in &inputs.mesh_sources {
            let version =
                mesh_version(world, assets, slot).map_err(|error| inputs.context(source, error))?;
            catalog.mesh_versions.insert(slot, version);
        }
        for (&slot, &source) in &inputs.texture_sources {
            let version = texture_version(world, assets, slot)
                .map_err(|error| inputs.context(source, error))?;
            catalog.texture_versions.insert(slot, version);
        }
        let materials = inputs
            .materials
            .iter()
            .map(|(key, input)| {
                let recipe = input
                    .map_textures(|texture| texture.slot)
                    .prepare(world, &catalog.texture_versions)?;
                Ok((key, catalog.materials.intern(recipe)))
            })
            .collect::<Result<BTreeMap<_, _>, String>>()?;
        for key in &inputs.terrain_materials {
            let surface = SurfaceKey::Material(key.clone());
            catalog.terrain_materials.insert(
                key.clone(),
                BoundMaterial {
                    recipe: Arc::clone(&materials[&surface]),
                    key: surface,
                },
            );
        }
        for (key, input) in &inputs.objects {
            let binding = |material: &SurfaceKey| BoundMaterial {
                key: material.clone(),
                recipe: Arc::clone(&materials[material]),
            };
            catalog.definitions.insert(
                key.clone(),
                Arc::new(PreparedObject {
                    parts: input
                        .parts
                        .iter()
                        .map(|part| PreparedPart {
                            name: part.name.clone(),
                            geometry: part.geometry,
                            material: binding(&part.stock),
                        })
                        .collect(),
                    tiers: input
                        .tiers
                        .iter()
                        .map(|(&tier, key)| (tier, binding(key)))
                        .collect(),
                }),
            );
        }
        catalog.bind_spatial_slots(world, |binding, error| inputs.context(binding, error))?;
        catalog.layouts = inputs.layouts.clone();
        Ok(catalog)
    }

    pub fn terrain_material(&self, key: &RecordKey) -> Option<&Arc<PreparedMaterial>> {
        self.terrain_materials
            .get(key)
            .map(|material| &material.recipe)
    }

    pub fn terrain_material_keys(&self) -> impl Iterator<Item = &RecordKey> {
        self.terrain_materials.keys()
    }

    fn bind_spatial_slots(
        &mut self,
        world: &WorldIndex,
        mut context: impl FnMut(&RecordBase, String) -> String,
    ) -> Result<(), String> {
        self.bases.reserve(world.record_bases.len());
        self.base_definitions.reserve(world.record_bases.len());
        self.multipart_draws.reserve(world.record_bases.len());
        let textures: BTreeMap<_, _> = world
            .textures
            .iter()
            .map(|texture| (texture.id.as_str(), texture.format))
            .collect();
        for (slot, binding) in world.record_bases.iter().enumerate() {
            let object = self
                .definitions
                .get(&binding.definition)
                .ok_or_else(|| context(binding, "missing prepared definition".into()))?;
            let (base, multipart) = object
                .project(world, binding)
                .map_err(|error| context(binding, error))?;
            let aliases = self
                .record_slots
                .entry(binding.definition.clone())
                .or_default();
            if aliases.is_empty() {
                let draws = multipart
                    .as_deref()
                    .unwrap_or_else(|| std::slice::from_ref(&base));
                for (part, draw) in object.parts.iter().zip(draws) {
                    let mesh = part.geometry.mesh_slot().map(|slot| &world.meshes[slot]);
                    validate_base_materials(draw, mesh, &textures).map_err(|error| {
                        let error = match &part.name {
                            Some(name) => format!("slot {name:?}: {error}"),
                            None => error.to_string(),
                        };
                        context(binding, error)
                    })?;
                }
            }
            aliases.push(slot);
            self.base_definitions.push(Arc::clone(object));
            self.bases.push(base);
            self.multipart_draws.push(multipart);
        }
        if self.record_slots.len() != self.definitions.len() {
            return Err("unused prepared object definition".into());
        }
        Ok(())
    }

    /// Check that the header uses the same bindings and relevant asset metadata.
    pub fn check_world(&self, world: &WorldIndex) -> Result<(), String> {
        if self.bases.len() != world.record_bases.len() {
            return Err("native catalogue binding count differs from the world".into());
        }
        for ((base, object), binding) in self
            .bases
            .iter()
            .zip(&self.base_definitions)
            .zip(&world.record_bases)
        {
            let same_definition = self
                .definitions
                .get(&binding.definition)
                .is_some_and(|definition| Arc::ptr_eq(object, definition));
            if base.id != binding.id || base.origin != binding.origin || !same_definition {
                return Err(format!(
                    "native catalogue does not match world binding {}",
                    binding.id
                ));
            }
        }
        let layouts = LayoutProofs::read(
            world,
            self.mesh_versions.keys().copied(),
            self.texture_versions.keys().copied(),
        )?;
        if layouts != self.layouts {
            return Err("native catalogue asset layouts differ from the world".into());
        }
        Ok(())
    }

    pub fn bases(&self) -> &[BaseObject] {
        &self.bases
    }

    pub fn base(&self, slot: usize) -> Option<&BaseObject> {
        self.bases.get(slot)
    }

    fn definition(&self, slot: usize) -> Option<&PreparedObject> {
        self.base_definitions.get(slot).map(Arc::as_ref)
    }

    /// The authored binding for the stock material or an explicit tier.
    pub fn material_key(&self, base: usize, tier: usize) -> Option<&RecordKey> {
        let definition = self.definition(base)?;
        let binding = definition.binding(0, tier)?;
        if tier == 0
            && definition
                .parts
                .iter()
                .any(|part| part.material.key != binding.key)
        {
            return None;
        }
        match &binding.key {
            SurfaceKey::Material(key) => Some(key),
            SurfaceKey::Model(..) | SurfaceKey::Object(..) => None,
        }
    }

    pub fn prepared_material(&self, base: usize, tier: usize) -> Option<&Arc<PreparedMaterial>> {
        let definition = self.definition(base)?;
        if tier == 0 && definition.parts.len() > 1 {
            return None;
        }
        Some(&definition.binding(0, tier)?.recipe)
    }

    pub fn prepared_part_material(
        &self,
        base: usize,
        part: usize,
        tier: usize,
    ) -> Option<&Arc<PreparedMaterial>> {
        let definition = self.definition(base)?;
        definition.parts.get(part)?;
        Some(&definition.binding(part, tier)?.recipe)
    }

    pub(super) fn multipart_draws(&self, base: usize) -> Option<&[BaseObject]> {
        self.multipart_draws.get(base)?.as_deref()
    }

    pub fn stock_draw_parts(&self, base: usize) -> &[BaseObject] {
        self.multipart_draws(base)
            .unwrap_or_else(|| self.bases.get(base).map_or(&[], std::slice::from_ref))
    }

    pub fn draw_slot_name(&self, base: usize, part: usize) -> Option<&str> {
        self.definition(base)?.parts.get(part)?.name.as_deref()
    }

    pub fn texture_versions(&self) -> impl Iterator<Item = (usize, TextureVersion)> + '_ {
        self.texture_versions
            .iter()
            .map(|(&slot, &version)| (slot, version))
    }

    pub fn mesh_versions(&self) -> impl Iterator<Item = (usize, ResourceFingerprint)> + '_ {
        self.mesh_versions
            .iter()
            .map(|(&slot, &version)| (slot, version))
    }

    /// World-local aliases of a stable definition, in resolved base slot order.
    pub fn base_slots(&self, key: &RecordKey) -> &[usize] {
        self.record_slots.get(key).map_or(&[], Vec::as_slice)
    }

    /// Compare native bindings and shared asset backing with the same binding order.
    pub fn changed_base_slots(&self, next: &Self) -> BTreeSet<usize> {
        let mut changed = self.changed_geometry_base_slots(next);
        changed.extend(
            (0..self.bases.len().max(next.bases.len()))
                .filter(|&slot| self.definition(slot) != next.definition(slot)),
        );
        changed
    }

    /// Compare geometry choices, checked layout and backing with the same binding order.
    pub fn changed_geometry_base_slots(&self, next: &Self) -> BTreeSet<usize> {
        (0..self.bases.len().max(next.bases.len()))
            .filter(|&slot| {
                self.geometries(slot).ne(next.geometries(slot))
                    || next
                        .geometries(slot)
                        .filter_map(PreparedGeometry::mesh_slot)
                        .any(|mesh| {
                            self.mesh_versions.get(&mesh) != next.mesh_versions.get(&mesh)
                                || self.layouts.meshes.get(&mesh) != next.layouts.meshes.get(&mesh)
                        })
            })
            .collect()
    }

    fn geometries(&self, slot: usize) -> impl Iterator<Item = PreparedGeometry> {
        self.definition(slot)
            .into_iter()
            .flat_map(|object| object.parts.iter().map(|part| part.geometry))
    }
}

pub fn texture_version(
    world: &WorldIndex,
    assets: &Vfs,
    slot: usize,
) -> Result<TextureVersion, String> {
    let texture = world.textures.get(slot).ok_or("unknown texture slot")?;
    let len = texture.layout().ok_or("invalid texture layout")?.byte_len();
    let version = asset_version(assets, &texture.key, len, "texture")?;
    Ok(version.into())
}

pub fn mesh_version(
    world: &WorldIndex,
    assets: &Vfs,
    slot: usize,
) -> Result<ResourceFingerprint, String> {
    let mesh = world.meshes.get(slot).ok_or("unknown mesh slot")?;
    mesh.validate().map_err(|error| error.to_string())?;
    let len = mesh.byte_len().ok_or("invalid mesh layout")?;
    asset_version(assets, &mesh.key, len, "mesh")
}

fn asset_version(
    assets: &Vfs,
    key: &str,
    len: u64,
    kind: &str,
) -> Result<ResourceFingerprint, String> {
    let payload_len = assets
        .resource_len(key)
        .map_err(|error| format!("{key}: {error}"))?;
    if payload_len != len {
        return Err(format!(
            "{key}: expected {len} {kind} payload bytes, found {payload_len}"
        ));
    }
    let version = assets
        .resource_fingerprint(key, len)
        .map_err(|error| format!("{key}: {error}"))?
        .fingerprint;
    if version.len != len {
        return Err(format!("{key} has incorrect {kind} payload length"));
    }
    Ok(version)
}
