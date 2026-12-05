use std::collections::{BTreeMap, btree_map::Entry};

use mundus_records::{Lookup, RecordKey, ReferenceView, Snapshot, storage::RecordStore};
use serde::{Deserialize, Serialize};

use super::{
    Material, NativeCatalog, ObjectDefinition, ObjectGeometry, PreparedGeometry, PreparedMaterial,
    PreparedModelSlot, ResourceBindings, SurfaceKey, Texture, TextureVersion, resources::Image,
};
use crate::{BaseAlpha, Bounds, LodMaterial, RecordBase, TextureFormat, WorldIndex, valid_color};

const ROLES: [TextureFormat; 3] = [
    TextureFormat::BaseColorSrgb,
    TextureFormat::NormalXy,
    TextureFormat::MetallicRoughness,
];

#[derive(Debug, Serialize)]
pub(super) struct ObjectInput {
    pub parts: Vec<ObjectPartInput>,
    pub tiers: BTreeMap<usize, SurfaceKey>,
}

#[derive(Debug, Serialize)]
pub(super) struct ObjectPartInput {
    pub name: Option<String>,
    pub geometry: PreparedGeometry,
    pub stock: SurfaceKey,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MaterialInput<Texture = u32> {
    pub color: [f32; 3],
    pub alpha: BaseAlpha,
    pub textures: [Option<Texture>; 3],
}

impl<Texture> MaterialInput<Texture> {
    pub fn map_textures<'a, Output>(
        &'a self,
        mut map: impl FnMut(&'a Texture) -> Output,
    ) -> MaterialInput<Output> {
        MaterialInput {
            color: self.color,
            alpha: self.alpha,
            textures: self
                .textures
                .each_ref()
                .map(|slot| slot.as_ref().map(&mut map)),
        }
    }
}

impl MaterialInput {
    pub fn prepare(
        self,
        world: &WorldIndex,
        versions: &BTreeMap<usize, TextureVersion>,
    ) -> Result<PreparedMaterial, String> {
        if !valid_color(self.color) || !self.alpha.is_valid() {
            return Err("invalid material color or alpha".into());
        }
        let mut ids = [None, None, None];
        let mut backing = [None; 3];
        for (index, slot) in self.textures.into_iter().enumerate() {
            if let Some(slot) = slot {
                let slot = slot as usize;
                let asset = world
                    .textures
                    .get(slot)
                    .ok_or("invalid prepared texture slot")?;
                if asset.format != ROLES[index] {
                    return Err(format!("{} is not a {:?} texture", asset.key, ROLES[index]));
                }
                ids[index] = Some(asset.id.clone());
                backing[index] = Some(
                    *versions
                        .get(&slot)
                        .ok_or("missing prepared texture backing")?,
                );
            }
        }
        let [
            base_color_texture,
            normal_texture,
            metallic_roughness_texture,
        ] = ids;
        Ok(PreparedMaterial {
            texture_slots: self.textures,
            surface: LodMaterial {
                color: self.color,
                alpha: self.alpha,
                base_color_texture,
                normal_texture,
                metallic_roughness_texture,
            },
            textures: backing,
        })
    }
}

/// Managed selectors identify the accepted input even when multiple keys share
/// one physical slot, or a later image change gives them separate slots.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(super) enum ManagedTexture {
    Image(RecordKey),
    ModelBaseColor(RecordKey, Option<String>),
    ModelMetallicRoughness(RecordKey, Option<String>),
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(super) enum TextureSource {
    Fixed(u32),
    Managed(ManagedTexture),
}

#[derive(Debug)]
pub(super) struct TextureInput {
    pub slot: u32,
    pub source: TextureSource,
}

impl TextureInput {
    fn new(slot: u32, managed: Option<ManagedTexture>) -> Self {
        Self {
            slot,
            source: managed.map_or(TextureSource::Fixed(slot), TextureSource::Managed),
        }
    }
}

/// Checked technical descriptors used by a prepared catalogue. This excludes
/// mesh bounds and LOD quality, which belong to spatial and render products.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub(super) struct LayoutProofs {
    pub meshes: BTreeMap<usize, [u8; 32]>,
    pub textures: BTreeMap<usize, [u8; 32]>,
}

impl LayoutProofs {
    pub fn read(
        world: &WorldIndex,
        mesh_slots: impl IntoIterator<Item = usize>,
        texture_slots: impl IntoIterator<Item = usize>,
    ) -> Result<Self, String> {
        let meshes = mesh_slots
            .into_iter()
            .map(|slot| {
                let mesh = world.meshes.get(slot).ok_or("missing mesh descriptor")?;
                Ok((
                    slot,
                    layout_proof(&(
                        &mesh.id,
                        &mesh.key,
                        mesh.byte_len(),
                        mesh.tangents,
                        mesh.skin.is_some(),
                        mesh.lods.len(),
                    ))?,
                ))
            })
            .collect::<Result<_, String>>()?;
        let textures = texture_slots
            .into_iter()
            .map(|slot| {
                let texture = world
                    .textures
                    .get(slot)
                    .ok_or("missing texture descriptor")?;
                Ok((slot, layout_proof(&texture)?))
            })
            .collect::<Result<_, String>>()?;
        Ok(Self { meshes, textures })
    }
}

fn layout_proof(layout: &impl Serialize) -> Result<[u8; 32], String> {
    let mut hash = blake3::Hasher::new_derive_key("mundus.records/native-resource-layout/v1");
    serde_json::to_writer(&mut hash, layout).map_err(|error| error.to_string())?;
    Ok(*hash.finalize().as_bytes())
}

/// The exact typed inputs of the prepared catalogue, resolved once from the
/// accepted snapshot before cache lookup. Resource checks use the effective VFS.
pub struct CatalogInputs<'a> {
    pub(super) world: &'a WorldIndex,
    snapshot: &'a Snapshot,
    pub(super) objects: BTreeMap<RecordKey, ObjectInput>,
    pub(super) materials: BTreeMap<SurfaceKey, MaterialInput<TextureInput>>,
    pub(super) terrain_materials: std::collections::BTreeSet<RecordKey>,
    pub(super) mesh_sources: BTreeMap<usize, &'a RecordBase>,
    pub(super) texture_sources: BTreeMap<usize, &'a RecordBase>,
    pub(super) fixed_textures: std::collections::BTreeSet<usize>,
    pub(super) managed_textures: BTreeMap<ManagedTexture, u32>,
    pub(super) layouts: LayoutProofs,
}

impl<'a> CatalogInputs<'a> {
    pub fn resolve(world: &'a WorldIndex, store: &'a RecordStore) -> Result<Self, String> {
        Self::resolve_with_resources(world, store, &ResourceBindings::default())
    }

    pub fn resolve_with_resources(
        world: &'a WorldIndex,
        store: &'a RecordStore,
        resources: &ResourceBindings,
    ) -> Result<Self, String> {
        Self::resolve_with_terrain_keys(
            world,
            store,
            resources,
            resources.terrain_materials.iter().cloned(),
        )
    }

    pub fn resolve_with_terrain_keys(
        world: &'a WorldIndex,
        store: &'a RecordStore,
        resources: &ResourceBindings,
        terrain_keys: impl IntoIterator<Item = RecordKey>,
    ) -> Result<Self, String> {
        let mut inputs = Self {
            world,
            snapshot: store.snapshot(),
            objects: BTreeMap::new(),
            materials: BTreeMap::new(),
            terrain_materials: terrain_keys.into_iter().collect(),
            mesh_sources: BTreeMap::new(),
            texture_sources: BTreeMap::new(),
            fixed_textures: Default::default(),
            managed_textures: BTreeMap::new(),
            layouts: LayoutProofs::default(),
        };
        if world.record_bases.is_empty() && inputs.terrain_materials.is_empty() {
            return Ok(inputs);
        }
        let assets = AssetSlots {
            meshes: world
                .meshes
                .iter()
                .enumerate()
                .map(|(slot, asset)| (asset.key.as_str(), slot))
                .collect(),
            textures: world
                .textures
                .iter()
                .enumerate()
                .map(|(slot, asset)| (asset.key.as_str(), slot))
                .collect(),
            resources,
        };
        for binding in &world.record_bases {
            if inputs.objects.contains_key(&binding.definition) {
                continue;
            }
            let winner = match inputs.snapshot.outcome(&binding.definition) {
                Lookup::Found(winner) => winner,
                Lookup::Removed(_) => {
                    return Err(inputs.context(binding, "ObjectDefinition was removed"));
                }
                Lookup::Missing => {
                    return Err(inputs.context(binding, "ObjectDefinition is missing"));
                }
            };
            let view = store
                .view_winner(winner)
                .map_err(|error| inputs.context(binding, error))?;
            let result =
                inputs.add_object(store, binding, ObjectDefinition::project(view), &assets);
            result.map_err(|error| inputs.context(binding, error))?;
        }
        for key in &inputs.terrain_materials {
            let view = store.view(key).ok_or_else(|| {
                format!("TerrainLayer requires missing or removed Material {key}")
            })?;
            let color = Material::terrain_color(view)
                .map_err(|error| format!("TerrainLayer Material {key}: {error}"))?;
            inputs
                .materials
                .entry(SurfaceKey::Material(key.clone()))
                .or_insert(MaterialInput {
                    color,
                    alpha: BaseAlpha::default(),
                    textures: [None, None, None],
                });
        }
        for texture in inputs
            .materials
            .values()
            .flat_map(|material| material.textures.iter().flatten())
        {
            match &texture.source {
                TextureSource::Fixed(slot) => {
                    inputs.fixed_textures.insert(*slot as usize);
                }
                TextureSource::Managed(source) => {
                    if let Some(previous) =
                        inputs.managed_textures.insert(source.clone(), texture.slot)
                        && previous != texture.slot
                    {
                        return Err("managed texture selector has conflicting backings".into());
                    }
                }
            }
        }
        inputs.layouts = LayoutProofs::read(
            world,
            inputs.mesh_sources.keys().copied(),
            inputs.texture_sources.keys().copied(),
        )?;
        Ok(inputs)
    }

    fn add_object(
        &mut self,
        store: &RecordStore,
        binding: &'a RecordBase,
        definition: Result<ObjectDefinition<'_>, String>,
        assets: &AssetSlots<'_>,
    ) -> Result<(), String> {
        let definition = definition?;
        let tiers = definition
            .tiers
            .iter()
            .map(|(&level, &reference)| {
                Ok((
                    level,
                    self.bind_material(store, binding, assets, reference)?,
                ))
            })
            .collect::<Result<_, String>>()?;
        let parts = match definition.geometry {
            ObjectGeometry::Model { model } => {
                self.bind_model(store, binding, assets, model.key(), definition)?
            }
            ObjectGeometry::Primitive { primitive } => vec![self.bind_single(
                store,
                binding,
                assets,
                PreparedGeometry::Primitive(primitive),
                definition.material,
            )?],
            ObjectGeometry::Mesh { key } => {
                let geometry = self.bind_mesh(assets, binding, key)?;
                vec![self.bind_single(store, binding, assets, geometry, definition.material)?]
            }
        };
        self.objects
            .insert(binding.definition.clone(), ObjectInput { parts, tiers });
        Ok(())
    }

    fn bind_material(
        &mut self,
        store: &RecordStore,
        binding: &'a RecordBase,
        assets: &AssetSlots<'_>,
        reference: ReferenceView<'_>,
    ) -> Result<SurfaceKey, String> {
        let key = SurfaceKey::Material(reference.key());
        if let Entry::Vacant(entry) = self.materials.entry(key.clone()) {
            let recipe = material_input(self.world, store, reference, assets)?;
            record_texture_sources(&mut self.texture_sources, binding, &recipe);
            entry.insert(recipe);
        }
        Ok(key)
    }

    fn bind_single(
        &mut self,
        store: &RecordStore,
        binding: &'a RecordBase,
        assets: &AssetSlots<'_>,
        geometry: PreparedGeometry,
        material: Option<ReferenceView<'_>>,
    ) -> Result<ObjectPartInput, String> {
        let material = material.ok_or("stock geometry requires an explicit Material")?;
        Ok(ObjectPartInput {
            name: None,
            geometry,
            stock: self.bind_material(store, binding, assets, material)?,
        })
    }

    fn bind_model(
        &mut self,
        store: &RecordStore,
        binding: &'a RecordBase,
        assets: &AssetSlots<'_>,
        model: RecordKey,
        definition: ObjectDefinition<'_>,
    ) -> Result<Vec<ObjectPartInput>, String> {
        let prepared = assets
            .resources
            .models
            .get(&model)
            .ok_or_else(|| format!("Model {model} has no prepared geometry"))?;
        let slots = &prepared.slots;
        if slots.is_empty()
            || slots.iter().any(|slot| {
                slot.slot
                    .as_deref()
                    .map_or(slots.len() > 1, |name| name.trim().is_empty())
            })
            || slots.windows(2).any(|pair| pair[0].slot >= pair[1].slot)
        {
            return Err(format!(
                "Model {model} requires nonempty, unique, ordered material slots"
            ));
        }
        let mut overrides = definition.base_color_overrides;
        let mut parts = Vec::with_capacity(slots.len());
        let mut bounds = None;
        for slot in slots {
            let geometry = self.bind_mesh(assets, binding, &slot.mesh)?;
            let mesh = &self.world.meshes[geometry.mesh_slot().expect("checked mesh slot")];
            bounds = Some(bounds.map_or(mesh.bounds, |bounds: Bounds| bounds.union(mesh.bounds)));
            let channel_override = slot.slot.as_deref().and_then(|slot| overrides.remove(slot));
            let stock = match (definition.material, channel_override) {
                (Some(material), None) => self.bind_material(store, binding, assets, material)?,
                (full_material, channel_override) => {
                    let key = if channel_override.is_some() {
                        SurfaceKey::Object(binding.definition.clone(), slot.slot.clone())
                    } else {
                        SurfaceKey::Model(model.clone(), slot.slot.clone())
                    };
                    if let Entry::Vacant(entry) = self.materials.entry(key.clone()) {
                        let mut recipe = match full_material {
                            Some(reference) => {
                                material_input(self.world, store, reference, assets)?
                            }
                            None => model_material(self.world, assets, &model, slot)?,
                        };
                        if let Some(texture) = channel_override {
                            let name = slot.slot.as_deref().expect("an override names the slot");
                            if recipe.textures[0].is_none() {
                                return Err(format!(
                                    "Model {model} lacks baseColor in slot {name:?}"
                                ));
                            }
                            recipe.textures[0] = Some(
                                texture_input(self.world, store, assets, texture, ROLES[0])
                                    .map_err(|error| {
                                        format!("Model {model} slot {name:?}: {error}")
                                    })?,
                            );
                        }
                        record_texture_sources(&mut self.texture_sources, binding, &recipe);
                        entry.insert(recipe);
                    }
                    key
                }
            };
            parts.push(ObjectPartInput {
                name: slot.slot.clone(),
                geometry,
                stock,
            });
        }
        if let Some((name, _)) = overrides.first_key_value() {
            return Err(format!("Model {model} has no material slot {name:?}"));
        }
        if bounds != Some(prepared.bounds) {
            return Err(format!(
                "Model {model} bounds do not match its prepared mesh parts"
            ));
        }
        Ok(parts)
    }
    fn bind_mesh(
        &mut self,
        assets: &AssetSlots<'_>,
        binding: &'a RecordBase,
        key: &str,
    ) -> Result<PreparedGeometry, String> {
        let slot = *assets
            .meshes
            .get(key)
            .ok_or_else(|| format!("no mesh descriptor for {key}"))?;
        self.mesh_sources.entry(slot).or_insert(binding);
        Ok(PreparedGeometry::Mesh(
            u32::try_from(slot).map_err(|_| "mesh slot exceeds u32")?,
        ))
    }

    pub(super) fn context(&self, binding: &RecordBase, error: impl std::fmt::Display) -> String {
        let source = match self.snapshot.outcome(&binding.definition) {
            Lookup::Found(winner) | Lookup::Removed(winner) => {
                let provider = self
                    .snapshot
                    .package(winner.provider)
                    .expect("indexed provider");
                format!(" from {provider} ({})", winner.source)
            }
            Lookup::Missing => String::new(),
        };
        format!(
            "{} base {} ({}){source}: {error}",
            self.world.id, binding.id, binding.definition
        )
    }

    pub fn fingerprint(&self) -> Result<[u8; 32], String> {
        let mut hash = blake3::Hasher::new_derive_key("mundus.records/native-catalog/v8");
        let invalid = |error: serde_json::Error| error.to_string();
        serde_json::to_writer(
            &mut hash,
            &(&self.objects, &self.layouts.meshes, &self.terrain_materials),
        )
        .map_err(invalid)?;
        for (key, material) in &self.materials {
            let recipe = material.map_textures(|texture| &texture.source);
            serde_json::to_writer(&mut hash, &("material", key, recipe)).map_err(invalid)?;
        }
        for &slot in &self.fixed_textures {
            serde_json::to_writer(&mut hash, &("fixed", slot, &self.layouts.textures[&slot]))
                .map_err(invalid)?;
        }
        for (source, &slot) in &self.managed_textures {
            let texture = &self.world.textures[slot as usize];
            serde_json::to_writer(
                &mut hash,
                &(
                    "managed",
                    source,
                    texture.format,
                    texture.width,
                    texture.height,
                ),
            )
            .map_err(invalid)?;
        }
        Ok(*hash.finalize().as_bytes())
    }

    pub fn build(
        &self,
        assets: &mundus_vfs::Vfs,
        previous: Option<&NativeCatalog>,
    ) -> Result<NativeCatalog, String> {
        NativeCatalog::from_inputs(self, assets, previous)
    }
}

struct AssetSlots<'a> {
    meshes: BTreeMap<&'a str, usize>,
    textures: BTreeMap<&'a str, usize>,
    resources: &'a ResourceBindings,
}

fn record_texture_sources<'a>(
    sources: &mut BTreeMap<usize, &'a RecordBase>,
    binding: &'a RecordBase,
    recipe: &MaterialInput<TextureInput>,
) {
    for texture in recipe.textures.iter().flatten() {
        sources.entry(texture.slot as usize).or_insert(binding);
    }
}

fn model_material(
    world: &WorldIndex,
    assets: &AssetSlots<'_>,
    model: &RecordKey,
    slot: &PreparedModelSlot,
) -> Result<MaterialInput<TextureInput>, String> {
    let bind =
        |key: Option<&str>, role, source: fn(RecordKey, Option<String>) -> ManagedTexture| {
            key.map(|key| {
                assets.texture_slot(world, key, role).map(|prepared| {
                    TextureInput::new(prepared, Some(source(model.clone(), slot.slot.clone())))
                })
            })
            .transpose()
            .map_err(|error| format!("Model {model} slot {:?}: {error}", slot.slot))
        };
    Ok(MaterialInput {
        color: slot.color,
        alpha: slot.alpha,
        textures: [
            bind(
                slot.base_color_texture.as_deref(),
                ROLES[0],
                ManagedTexture::ModelBaseColor,
            )?,
            None,
            bind(
                slot.metallic_roughness_texture.as_deref(),
                ROLES[2],
                ManagedTexture::ModelMetallicRoughness,
            )?,
        ],
    })
}

impl AssetSlots<'_> {
    fn texture_slot(
        &self,
        world: &WorldIndex,
        key: &str,
        role: TextureFormat,
    ) -> Result<u32, String> {
        let slot = *self
            .textures
            .get(key)
            .ok_or_else(|| format!("no texture descriptor for VFS resource {key}"))?;
        let descriptor = &world.textures[slot];
        if descriptor.format != role {
            return Err(format!(
                "{key} expects {role:?}, world descriptor layout format is {:?}",
                descriptor.format,
            ));
        }
        u32::try_from(slot).map_err(|_| "texture slot exceeds u32".into())
    }
}

fn material_input(
    world: &WorldIndex,
    store: &RecordStore,
    reference: ReferenceView<'_>,
    assets: &AssetSlots<'_>,
) -> Result<MaterialInput<TextureInput>, String> {
    let key = reference.key();
    let view = store
        .view_reference(reference)
        .ok_or_else(|| format!("{key}: required material is missing"))?;
    let material = Material::project(view).map_err(|error| format!("{key}: {error}"))?;
    if !valid_color(material.color) || !material.alpha.is_valid() {
        return Err(format!("{key}: invalid material color or alpha"));
    }
    let links = [
        material.base_color_texture,
        material.normal_texture,
        material.metallic_roughness_texture,
    ];
    let mut textures = [const { None }; 3];
    for (index, (link, role)) in links.into_iter().zip(ROLES).enumerate() {
        if let Some(link) = link {
            textures[index] = Some(
                texture_input(world, store, assets, link, role)
                    .map_err(|error| format!("{key}: {error}"))?,
            );
        }
    }
    Ok(MaterialInput {
        color: material.color,
        alpha: material.alpha,
        textures,
    })
}

fn texture_input(
    world: &WorldIndex,
    store: &RecordStore,
    assets: &AssetSlots<'_>,
    link: ReferenceView<'_>,
    role: TextureFormat,
) -> Result<TextureInput, String> {
    let target = link.key();
    let view = store
        .view_reference(link)
        .ok_or_else(|| format!("required Texture {target} is missing"))?;
    let texture = Texture::project(view).map_err(|error| format!("{target}: {error}"))?;
    if texture.interpretation != role {
        return Err(format!("{target} is not a {role:?} texture"));
    }
    let image_key = texture.image.key();
    let view = store
        .view_reference(texture.image)
        .ok_or_else(|| format!("{target} requires Image {image_key}"))?;
    let image = Image::project(view).map_err(|error| format!("{target} → {image_key}: {error}"))?;
    if image.interpretation != role {
        return Err(format!(
            "{target}: Image {image_key} does not supply {role:?}"
        ));
    }
    let key = if image.prepared {
        image.payload
    } else {
        assets
            .resources
            .image_textures
            .get(&image_key)
            .ok_or_else(|| format!("{target}: Image {image_key} has not been prepared"))?
    };
    let slot = assets
        .texture_slot(world, key, role)
        .map_err(|error| format!("{target} → {image_key}: {error}"))?;
    Ok(TextureInput::new(
        slot,
        (!image.prepared).then(|| ManagedTexture::Image(image_key)),
    ))
}
