//! Checked native definitions and prepared geometry and surface bindings.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    sync::Arc,
};

use mundus_records::{
    Lookup, RecordKey, ReferenceView, Registry, parse_schemas, storage::RecordStore,
};
use mundus_vfs::{ResourceFingerprint, Vfs};
use serde::{Deserialize, Serialize};

use crate::{
    BaseGeometry, BaseObject, LodMaterial, Primitive, RecordBase, TextureFormat, WorldIndex,
    records::validate_base_materials, valid_color, validate_id,
};

mod interning;
mod prepared;
mod projections;

use interning::MaterialInterner;
pub use interning::{PreparedMaterial, TextureVersion};
pub use projections::{Material, ObjectDefinition, ObjectGeometry, TextureExport};

pub const MATERIAL_SCHEMA: &str = "mundus.native.material";
pub const BASE_OBJECT_SCHEMA: &str = "mundus.native.base-object";
pub const TEXTURE_SCHEMA: &str = "mundus.native.texture";

pub fn is_native_schema(id: &str) -> bool {
    matches!(id, MATERIAL_SCHEMA | BASE_OBJECT_SCHEMA | TEXTURE_SCHEMA)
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
}

#[derive(Debug, PartialEq)]
struct PreparedObject {
    geometry: PreparedGeometry,
    material: BoundMaterial,
    tiers: BTreeMap<usize, BoundMaterial>,
}

impl PreparedObject {
    fn project(&self, world: &WorldIndex, binding: &RecordBase) -> BaseObject {
        let surface = self.material.recipe.surface();
        BaseObject {
            id: binding.id.clone(),
            geometry: match self.geometry {
                PreparedGeometry::Mesh(slot) => BaseGeometry::Mesh {
                    mesh: world.meshes[slot as usize].id.clone(),
                },
                PreparedGeometry::Primitive(primitive) => BaseGeometry::Primitive { primitive },
            },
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
        }
    }

    fn binding(&self, tier: usize) -> Option<&BoundMaterial> {
        if tier == 0 {
            Some(&self.material)
        } else {
            self.tiers.get(&tier)
        }
    }
}

/// Native projections belong to one canonical world index and Records snapshot.
/// Spatial aliases share the same resolved definition and material recipes.
#[derive(Debug, Default)]
pub struct SurfaceTable {
    definitions: BTreeMap<RecordKey, Arc<PreparedObject>>,
    record_slots: BTreeMap<RecordKey, Vec<usize>>,
    first_record_slot: usize,
    base_definitions: Vec<Arc<PreparedObject>>,
    texture_versions: BTreeMap<usize, TextureVersion>,
    inline_texture_updates: BTreeMap<usize, TextureVersion>,
    mesh_versions: BTreeMap<usize, ResourceFingerprint>,
    materials: Arc<MaterialInterner>,
}

impl PartialEq for SurfaceTable {
    fn eq(&self, other: &Self) -> bool {
        self.definitions == other.definitions
            && self.record_slots == other.record_slots
            && self.texture_versions == other.texture_versions
            && self.inline_texture_updates == other.inline_texture_updates
            && self.mesh_versions == other.mesh_versions
    }
}

impl SurfaceTable {
    pub fn has_record_bases(&self) -> bool {
        !self.base_definitions.is_empty()
    }

    pub fn build(
        world: &WorldIndex,
        store: &RecordStore,
        _registry: &Registry,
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
        let mesh_slots: BTreeMap<_, _> = world
            .meshes
            .iter()
            .enumerate()
            .map(|(slot, mesh)| (mesh.key.as_str(), slot))
            .collect();
        let mut table = Self {
            materials: previous.map_or_else(Arc::default, |table| table.materials.clone()),
            ..Self::default()
        };
        table.materials.prune();
        let mut materials = BTreeMap::new();
        let snapshot = store.snapshot();
        for binding in &world.record_bases {
            if table.definitions.contains_key(&binding.definition) {
                continue;
            }
            let key = &binding.definition;
            let binding_path = || format!("{} base {} ({key})", world.id, binding.id);
            let winner = match snapshot.outcome(key) {
                Lookup::Found(winner) => winner,
                Lookup::Removed(winner) => {
                    let provider = snapshot.package(winner.provider).expect("indexed provider");
                    return Err(format!(
                        "{}: ObjectDefinition removed by {provider} ({})",
                        binding_path(),
                        winner.source
                    ));
                }
                Lookup::Missing => {
                    return Err(format!("{}: ObjectDefinition is missing", binding_path()));
                }
            };
            let context = |error| {
                let provider = snapshot.package(winner.provider).expect("indexed provider");
                format!(
                    "{} from {provider} ({}): {error}",
                    binding_path(),
                    winner.source
                )
            };
            let view = store
                .view_winner(winner)
                .map_err(|error| context(error.to_string()))?;
            let definition = ObjectDefinition::project(view).map_err(context)?;
            let geometry = match definition.geometry {
                ObjectGeometry::Primitive { primitive } => PreparedGeometry::Primitive(primitive),
                ObjectGeometry::Mesh { key } => {
                    let slot = *mesh_slots.get(key).ok_or_else(|| {
                        context(format!("no mesh descriptor for VFS resource {key}"))
                    })?;
                    if let Entry::Vacant(entry) = table.mesh_versions.entry(slot) {
                        entry.insert(mesh_version(world, assets, slot).map_err(context)?);
                    }
                    PreparedGeometry::Mesh(
                        u32::try_from(slot).map_err(|_| context("mesh slot exceeds u32".into()))?,
                    )
                }
            };
            let mut bind_material = |reference: ReferenceView<'_>| {
                let recipe = match materials.entry(reference.packed_key()) {
                    Entry::Occupied(entry) => Arc::clone(entry.get()),
                    Entry::Vacant(entry) => {
                        let surface = resolve_material(world, &textures, store, reference)?;
                        let versions = surface_texture_versions(&surface, |name| {
                            let slot = texture_slots[name];
                            match table.texture_versions.entry(slot) {
                                Entry::Occupied(entry) => Ok(*entry.get()),
                                Entry::Vacant(entry) => {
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
                Ok::<_, String>(BoundMaterial {
                    key: reference.key(),
                    recipe,
                })
            };
            let material = bind_material(definition.material).map_err(context)?;
            let tiers = definition
                .tiers
                .into_iter()
                .map(|(level, reference)| Ok((level, bind_material(reference)?)))
                .collect::<Result<_, String>>()
                .map_err(context)?;
            let object = PreparedObject {
                geometry,
                material,
                tiers,
            };
            Self::validate_object(world, binding, &object, &textures).map_err(context)?;
            table.definitions.insert(key.clone(), Arc::new(object));
        }
        table.bind_spatial_slots(world)?;
        if let Some(previous) = previous {
            table.check_inline_texture_updates(previous, world, assets, &texture_slots)?;
        }
        Ok(table)
    }

    fn validate_object(
        world: &WorldIndex,
        binding: &RecordBase,
        object: &PreparedObject,
        textures: &BTreeMap<&str, TextureFormat>,
    ) -> Result<(), String> {
        let mesh = match object.geometry {
            PreparedGeometry::Primitive(primitive) => {
                if !primitive.is_valid() {
                    return Err("primitive dimensions must be finite and positive".into());
                }
                None
            }
            PreparedGeometry::Mesh(slot) => Some(
                world
                    .meshes
                    .get(slot as usize)
                    .ok_or("invalid prepared mesh slot")?,
            ),
        };
        let effective = object.project(world, binding);
        validate_base_materials(&effective, mesh, textures).map_err(|error| error.to_string())
    }

    fn bind_spatial_slots(&mut self, world: &WorldIndex) -> Result<(), String> {
        self.first_record_slot = world.base_objects.len();
        for (ordinal, binding) in world.record_bases.iter().enumerate() {
            let object = self.definitions.get(&binding.definition).ok_or_else(|| {
                format!(
                    "{} base {}: missing definition {}",
                    world.id, binding.id, binding.definition
                )
            })?;
            self.base_definitions.push(Arc::clone(object));
            self.record_slots
                .entry(binding.definition.clone())
                .or_default()
                .push(self.first_record_slot + ordinal);
        }
        if self.record_slots.len() != self.definitions.len() {
            return Err("unused prepared object definition".into());
        }
        Ok(())
    }

    fn check_inline_texture_updates(
        &mut self,
        previous: &Self,
        world: &WorldIndex,
        assets: &Vfs,
        texture_slots: &BTreeMap<&str, usize>,
    ) -> Result<(), String> {
        let retiring: BTreeMap<_, _> = previous
            .preview_texture_versions()
            .filter(|(slot, _)| !self.texture_versions.contains_key(slot))
            .collect();
        if !retiring.is_empty() {
            let used: BTreeSet<_> = world
                .base_objects
                .iter()
                .flat_map(inline_texture_names)
                .filter_map(|name| texture_slots.get(name).copied())
                .filter(|slot| retiring.contains_key(slot))
                .collect();
            for slot in used {
                let current = texture_version(world, assets, slot)?;
                self.inline_texture_updates.insert(slot, current);
            }
        }
        Ok(())
    }

    fn definition(&self, slot: usize) -> Option<&PreparedObject> {
        self.base_definitions
            .get(slot.checked_sub(self.first_record_slot)?)
            .map(Arc::as_ref)
    }

    /// The explicit record binding for a base/tier, if the tier has one.
    pub fn material_key(&self, base: usize, tier: usize) -> Option<&RecordKey> {
        Some(&self.definition(base)?.binding(tier)?.key)
    }

    pub fn prepared_material(&self, base: usize, tier: usize) -> Option<&Arc<PreparedMaterial>> {
        Some(&self.definition(base)?.binding(tier)?.recipe)
    }

    pub fn texture_versions(&self) -> impl Iterator<Item = (usize, TextureVersion)> + '_ {
        self.texture_versions
            .iter()
            .map(|(&slot, &version)| (slot, version))
    }

    /// Also includes backing still used by inline bases after Records stop using it.
    pub fn preview_texture_versions(&self) -> impl Iterator<Item = (usize, TextureVersion)> + '_ {
        self.texture_versions().chain(
            self.inline_texture_updates
                .iter()
                .map(|(&slot, &version)| (slot, version)),
        )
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

    /// Borrow an unchanged definition, or project a single base into an existing
    /// native reader. Callers must pass the canonical world for this table.
    pub fn base<'a>(&'a self, slot: usize, world: &'a WorldIndex) -> Cow<'a, BaseObject> {
        match self.definition(slot) {
            Some(object) => Cow::Owned(
                object.project(world, &world.record_bases[slot - self.first_record_slot]),
            ),
            None => Cow::Borrowed(&world.base_objects[slot]),
        }
    }

    /// Produce the complete native view for geometry, placement and surface consumers.
    /// Persist the canonical index separately; it owns the authoring links.
    pub fn project_world(&self, canonical: &Arc<WorldIndex>) -> Arc<WorldIndex> {
        if canonical.record_bases.is_empty() {
            return Arc::clone(canonical);
        }
        assert_eq!(self.base_definitions.len(), canonical.record_bases.len());
        let mut projected = (**canonical).clone();
        projected.base_objects.extend(
            canonical
                .record_bases
                .iter()
                .zip(&self.base_definitions)
                .map(|(binding, definition)| definition.project(canonical, binding)),
        );
        projected.record_bases.clear();
        Arc::new(projected)
    }

    /// Compare native bindings and shared texture backing on the same canonical index.
    pub fn changed_base_slots(&self, next: &Self, canonical: &WorldIndex) -> BTreeSet<usize> {
        let mut changed = self.changed_geometry_base_slots(next);
        for slot in self.record_range(next) {
            if self.definition(slot) != next.definition(slot) {
                changed.insert(slot);
            }
        }
        let versions: BTreeMap<_, _> = self.preview_texture_versions().collect();
        let changed_textures: BTreeSet<_> = next
            .preview_texture_versions()
            .filter(|(slot, version)| versions.get(slot) != Some(version))
            .map(|(slot, _)| canonical.textures[slot].id.as_str())
            .collect();
        if !changed_textures.is_empty() {
            changed.extend(
                canonical
                    .base_objects
                    .iter()
                    .enumerate()
                    .filter_map(|(slot, base)| {
                        inline_texture_names(base)
                            .any(|name| changed_textures.contains(name))
                            .then_some(slot)
                    }),
            );
        }
        changed
    }

    /// Compare geometry choices and their backing on the same canonical index.
    pub fn changed_geometry_base_slots(&self, next: &Self) -> BTreeSet<usize> {
        self.record_range(next)
            .filter(|&slot| {
                let before = self.definition(slot).map(|object| object.geometry);
                let after = next.definition(slot).map(|object| object.geometry);
                before != after
                    || after
                        .and_then(PreparedGeometry::mesh_slot)
                        .is_some_and(|mesh| {
                            self.mesh_versions.get(&mesh) != next.mesh_versions.get(&mesh)
                        })
            })
            .collect()
    }

    fn record_range(&self, next: &Self) -> std::ops::Range<usize> {
        let start = if self.has_record_bases() {
            self.first_record_slot
        } else {
            next.first_record_slot
        };
        start..start + self.base_definitions.len().max(next.base_definitions.len())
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

pub fn mesh_version(
    world: &WorldIndex,
    assets: &Vfs,
    slot: usize,
) -> Result<ResourceFingerprint, String> {
    let mesh = world.meshes.get(slot).ok_or("unknown mesh slot")?;
    mesh.validate().map_err(|error| error.to_string())?;
    let len = mesh.byte_len().ok_or("invalid mesh layout")?;
    let payload_len = assets
        .resource_len(&mesh.key)
        .map_err(|error| format!("{}: {error}", mesh.key))?;
    if payload_len != len {
        return Err(format!(
            "{}: expected {len} mesh payload bytes, found {payload_len}",
            mesh.key
        ));
    }
    let version = assets
        .resource_fingerprint(&mesh.key, len)
        .map_err(|error| format!("{}: {error}", mesh.key))?
        .fingerprint;
    if version.len != len {
        return Err(format!("{} has incorrect mesh payload length", mesh.key));
    }
    Ok(version)
}

fn inline_texture_names(base: &BaseObject) -> impl Iterator<Item = &str> {
    std::iter::once(0)
        .chain(base.lod_materials.keys().copied())
        .flat_map(|level| {
            let surface = base.material_at(level);
            [
                surface.base_color_texture,
                surface.normal_texture,
                surface.metallic_roughness_texture,
            ]
            .into_iter()
            .flatten()
        })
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

fn resolve_material(
    world: &WorldIndex,
    textures: &BTreeMap<&str, TextureFormat>,
    store: &RecordStore,
    reference: ReferenceView<'_>,
) -> Result<LodMaterial, String> {
    let key = reference.key();
    let view = store
        .view_reference(reference)
        .ok_or_else(|| format!("{key}: required material is missing"))?;
    let material = Material::project(view).map_err(|error| format!("{key}: {error}"))?;
    if !valid_color(material.color) || !material.alpha.is_valid() {
        return Err(format!("{key}: invalid material color or alpha"));
    }
    let texture = |link: Option<ReferenceView<'_>>, role: TextureFormat| {
        let Some(link) = link else {
            return Ok::<_, String>(None);
        };
        let target = link.key();
        let view = store
            .view_reference(link)
            .ok_or_else(|| format!("{key}: required texture {target} is missing"))?;
        let asset = TextureExport::project(view).map_err(|error| format!("{target}: {error}"))?;
        if asset.world != world.id || textures.get(asset.legacy_id) != Some(&role) {
            return Err(format!(
                "{key}: {target} ({} in {}) is not a {role:?} texture in {}",
                asset.legacy_id, asset.world, world.id
            ));
        }
        Ok(Some(asset.legacy_id.to_owned()))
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
