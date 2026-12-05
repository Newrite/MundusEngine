//! Checked native definitions and prepared geometry and surface bindings.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use mundus_records::{RecordKey, Registry, parse_schemas, storage::RecordStore};
use mundus_vfs::{ResourceFingerprint, Vfs};
use serde::{Deserialize, Serialize};

use crate::{
    BaseGeometry, BaseObject, Primitive, RecordBase, WorldIndex, records::validate_base_materials,
};

pub mod authoring;
mod inputs;
mod interning;
mod prepared;
mod projections;
mod resources;

pub use inputs::CatalogInputs;
use inputs::LayoutProofs;
use interning::MaterialInterner;
pub use interning::{PreparedMaterial, TextureVersion};
pub use projections::{Material, ObjectDefinition, ObjectGeometry, Texture};
pub use resources::{
    ImageSource, ModelSource, PreparedModel, ResourceBindings, ResourceDefinitions,
    resource_definitions,
};

pub const MATERIAL_SCHEMA: &str = "mundus.native.material";
pub const BASE_OBJECT_SCHEMA: &str = "mundus.native.base-object";
pub const TEXTURE_SCHEMA: &str = "mundus.native.texture";
pub const IMAGE_SCHEMA: &str = "mundus.native.image";
pub const MODEL_SCHEMA: &str = "mundus.native.model";

pub fn is_native_schema(id: &str) -> bool {
    matches!(
        id,
        MATERIAL_SCHEMA | BASE_OBJECT_SCHEMA | TEXTURE_SCHEMA | IMAGE_SCHEMA | MODEL_SCHEMA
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
    key: RecordKey,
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
struct PreparedObject {
    geometry: PreparedGeometry,
    material: BoundMaterial,
    tiers: BTreeMap<usize, BoundMaterial>,
}

impl PreparedObject {
    fn project(&self, world: &WorldIndex, binding: &RecordBase) -> Result<BaseObject, String> {
        let surface = self.material.recipe.surface();
        Ok(BaseObject {
            id: binding.id.clone(),
            geometry: self.geometry.project(world)?,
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

    fn binding(&self, tier: usize) -> Option<&BoundMaterial> {
        if tier == 0 {
            Some(&self.material)
        } else {
            self.tiers.get(&tier)
        }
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
    texture_versions: BTreeMap<usize, TextureVersion>,
    mesh_versions: BTreeMap<usize, ResourceFingerprint>,
    layouts: LayoutProofs,
    materials: Arc<MaterialInterner>,
}

impl PartialEq for NativeCatalog {
    fn eq(&self, other: &Self) -> bool {
        self.bases == other.bases
            && self.definitions == other.definitions
            && self.record_slots == other.record_slots
            && self.texture_versions == other.texture_versions
            && self.mesh_versions == other.mesh_versions
            && self.layouts == other.layouts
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
        for (key, input) in &inputs.objects {
            let binding = |material: &RecordKey| BoundMaterial {
                key: material.clone(),
                recipe: Arc::clone(&materials[material]),
            };
            catalog.definitions.insert(
                key.clone(),
                Arc::new(PreparedObject {
                    geometry: input.geometry,
                    material: binding(&input.stock),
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

    fn bind_spatial_slots(
        &mut self,
        world: &WorldIndex,
        mut context: impl FnMut(&RecordBase, String) -> String,
    ) -> Result<(), String> {
        self.bases.reserve(world.record_bases.len());
        self.base_definitions.reserve(world.record_bases.len());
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
            let base = object
                .project(world, binding)
                .map_err(|error| context(binding, error))?;
            let aliases = self
                .record_slots
                .entry(binding.definition.clone())
                .or_default();
            if aliases.is_empty() {
                let mesh = object.geometry.mesh_slot().map(|slot| &world.meshes[slot]);
                validate_base_materials(&base, mesh, &textures)
                    .map_err(|error| context(binding, error.to_string()))?;
            }
            aliases.push(slot);
            self.base_definitions.push(Arc::clone(object));
            self.bases.push(base);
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
        let binding = self.definition(base)?.binding(tier)?;
        // A per-object assembled surface has no separately authored Material.
        (!self.definitions.contains_key(&binding.key)).then_some(&binding.key)
    }

    pub fn prepared_material(&self, base: usize, tier: usize) -> Option<&Arc<PreparedMaterial>> {
        Some(&self.definition(base)?.binding(tier)?.recipe)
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
                let before = self.definition(slot).map(|object| object.geometry);
                let after = next.definition(slot).map(|object| object.geometry);
                before != after
                    || after
                        .and_then(PreparedGeometry::mesh_slot)
                        .is_some_and(|mesh| {
                            self.mesh_versions.get(&mesh) != next.mesh_versions.get(&mesh)
                                || self.layouts.meshes.get(&mesh) != next.layouts.meshes.get(&mesh)
                        })
            })
            .collect()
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
