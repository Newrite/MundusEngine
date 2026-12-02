//! Native surface definitions and their projection into existing world consumers.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use mundus_records::{
    Field, FieldKind, Lookup, RecordKey, RecordRef, RecordType, Registry, Schema,
    storage::RecordStore,
};
use serde::Deserialize;
use serde_json::Value;

use crate::{
    BaseAlpha, BaseGeometry, BaseObject, LodMaterial, TextureFormat, WorldIndex,
    records::validate_base_materials, valid_color, validate_id,
};

mod prepared;

pub const MATERIAL_SCHEMA: &str = "mundus.native.material";
pub const BASE_OBJECT_SCHEMA: &str = "mundus.native.base-object";
pub const TEXTURE_SCHEMA: &str = "mundus.native.texture";

/// The renderer-owned schema for a complete surface in the V8 material model.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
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
}

/// Stable companion address of a native V8 base and its authored bindings.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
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
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct TextureExport {
    pub world: String,
    pub legacy_id: String,
}

impl RecordType for TextureExport {
    const SCHEMA: &'static str = TEXTURE_SCHEMA;
}

pub fn is_native_schema(id: &str) -> bool {
    matches!(id, MATERIAL_SCHEMA | BASE_OBJECT_SCHEMA | TEXTURE_SCHEMA)
}

pub fn register(registry: &mut Registry) -> Result<(), String> {
    const MATERIAL_FIELDS: &[Field] = &[
        field(1, "color", FieldKind::Color, false),
        field(2, "alpha", FieldKind::Json, true),
        field(
            3,
            "baseColorTexture",
            FieldKind::Reference(TEXTURE_SCHEMA),
            true,
        ),
        field(
            4,
            "normalTexture",
            FieldKind::Reference(TEXTURE_SCHEMA),
            true,
        ),
        field(
            5,
            "metallicRoughnessTexture",
            FieldKind::Reference(TEXTURE_SCHEMA),
            true,
        ),
    ];
    const BASE_FIELDS: &[Field] = &[
        field(1, "world", FieldKind::Text, false),
        field(2, "legacyId", FieldKind::Text, false),
        field(3, "material", FieldKind::Reference(MATERIAL_SCHEMA), true),
        field(4, "tierNumbers", FieldKind::Json, true),
        field(
            5,
            "tierMaterials",
            FieldKind::ReferenceList(MATERIAL_SCHEMA),
            true,
        ),
    ];
    const TEXTURE_FIELDS: &[Field] = &[
        field(1, "world", FieldKind::Text, false),
        field(2, "legacyId", FieldKind::Text, false),
    ];
    for schema in [
        Schema {
            id: MATERIAL_SCHEMA,
            version: 1,
            fields: MATERIAL_FIELDS,
            validate: |value| {
                let material: Material = from_value(value)?;
                if valid_color(material.color) && material.alpha.is_valid() {
                    Ok(())
                } else {
                    Err("invalid material color or alpha".into())
                }
            },
        },
        Schema {
            id: BASE_OBJECT_SCHEMA,
            version: 1,
            fields: BASE_FIELDS,
            validate: |value| {
                let base: BaseObjectExport = from_value(value)?;
                validate_export_ids(&base.world, &base.legacy_id)?;
                if base.tier_numbers.len() != base.tier_materials.len() {
                    return Err("tierNumbers and tierMaterials must have equal lengths".into());
                }
                let tiers: BTreeSet<_> = base.tier_numbers.iter().copied().collect();
                if tiers.len() != base.tier_numbers.len() || tiers.contains(&0) {
                    return Err("tierNumbers must contain distinct nonzero tier numbers".into());
                }
                Ok(())
            },
        },
        Schema {
            id: TEXTURE_SCHEMA,
            version: 1,
            fields: TEXTURE_FIELDS,
            validate: |value| {
                let texture: TextureExport = from_value(value)?;
                validate_export_ids(&texture.world, &texture.legacy_id)
            },
        },
    ] {
        registry
            .register(schema)
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

const fn field(id: u16, name: &'static str, kind: FieldKind, optional: bool) -> Field {
    Field {
        id,
        name,
        kind,
        optional,
    }
}

fn from_value<T: serde::de::DeserializeOwned>(value: &Value) -> Result<T, String> {
    T::deserialize(value).map_err(|error| error.to_string())
}

fn validate_export_ids(world: &str, legacy_id: &str) -> Result<(), String> {
    validate_id(world)
        .and_then(|()| validate_id(legacy_id))
        .map_err(|error| error.to_string())
}

#[derive(Clone, Debug, PartialEq)]
struct BoundMaterial {
    key: RecordKey,
    surface: Arc<LodMaterial>,
}

/// Ranked and checked surface inputs. A native base slot is local to the
/// canonical World V8 index. The same material body is shared across its bases.
#[derive(Debug, Default, PartialEq)]
pub struct SurfaceTable {
    bases: BTreeMap<usize, BTreeMap<usize, BoundMaterial>>,
    exported_bases: BTreeMap<RecordKey, usize>,
}

impl SurfaceTable {
    pub fn has_base_exports(&self) -> bool {
        !self.exported_bases.is_empty()
    }

    pub fn build(
        world: &WorldIndex,
        store: &RecordStore,
        registry: &Registry,
    ) -> Result<Self, String> {
        let textures = texture_formats(world);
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
        let mut table = Self::default();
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
                        Arc::clone(entry.insert(Arc::new(resolve_material(
                            world,
                            &textures,
                            store,
                            registry,
                            material_key,
                        )?)))
                    }
                };
                bindings.insert(
                    tier,
                    BoundMaterial {
                        key: material_key.clone(),
                        surface,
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
        Ok(table)
    }

    /// The explicit record binding for a base/tier, if the tier has one.
    pub fn material_key(&self, base: usize, tier: usize) -> Option<&RecordKey> {
        Some(&self.bases.get(&base)?.get(&tier)?.key)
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
            .filter(|&slot| self.base(slot, canonical) != next.base(slot, canonical))
            .collect()
    }

    pub fn dependent_texture_slots(&self, world: &WorldIndex) -> impl Iterator<Item = usize> {
        let names: BTreeSet<_> = self
            .bases
            .values()
            .flatten()
            .flat_map(|(_, binding)| {
                [
                    binding.surface.base_color_texture.as_deref(),
                    binding.surface.normal_texture.as_deref(),
                    binding.surface.metallic_roughness_texture.as_deref(),
                ]
                .into_iter()
                .flatten()
            })
            .collect();
        world
            .textures
            .iter()
            .enumerate()
            .filter_map(|(slot, texture)| names.contains(texture.id.as_str()).then_some(slot))
            .collect::<Vec<_>>()
            .into_iter()
    }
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
        let surface = material.surface.as_ref();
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
    let texture = |link: Option<RecordRef<TextureExport>>, role: TextureFormat| {
        let Some(link) = link else {
            return Ok::<_, String>(None);
        };
        let target = link.key();
        let asset: TextureExport = store
            .read_typed(target, registry)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("{key}: required texture {target} is missing"))?;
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
