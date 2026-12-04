use std::collections::{BTreeMap, btree_map::Entry};

use mundus_records::{Lookup, RecordKey, ReferenceView, Snapshot, storage::RecordStore};
use serde::{Deserialize, Serialize};

use super::{
    Material, NativeCatalog, ObjectDefinition, ObjectGeometry, PreparedGeometry, PreparedMaterial,
    Texture, TextureVersion,
};
use crate::{BaseAlpha, LodMaterial, RecordBase, TextureFormat, WorldIndex, valid_color};

const ROLES: [TextureFormat; 3] = [
    TextureFormat::BaseColorSrgb,
    TextureFormat::NormalXy,
    TextureFormat::MetallicRoughness,
];

#[derive(Debug, Serialize)]
pub(super) struct ObjectInput {
    pub geometry: PreparedGeometry,
    pub stock: RecordKey,
    pub tiers: BTreeMap<usize, RecordKey>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MaterialInput {
    pub color: [f32; 3],
    pub alpha: BaseAlpha,
    pub textures: [Option<u32>; 3],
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

/// Checked technical descriptors used by a prepared catalogue. This excludes
/// mesh bounds and LOD quality, which belong to spatial and render products.
#[derive(Debug, Default, PartialEq, Serialize)]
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
    pub(super) materials: BTreeMap<RecordKey, MaterialInput>,
    pub(super) mesh_sources: BTreeMap<usize, &'a RecordBase>,
    pub(super) texture_sources: BTreeMap<usize, &'a RecordBase>,
    pub(super) layouts: LayoutProofs,
}

impl<'a> CatalogInputs<'a> {
    pub fn resolve(world: &'a WorldIndex, store: &'a RecordStore) -> Result<Self, String> {
        let mut inputs = Self {
            world,
            snapshot: store.snapshot(),
            objects: BTreeMap::new(),
            materials: BTreeMap::new(),
            mesh_sources: BTreeMap::new(),
            texture_sources: BTreeMap::new(),
            layouts: LayoutProofs::default(),
        };
        if world.record_bases.is_empty() {
            return Ok(inputs);
        }
        let mesh_slots: BTreeMap<_, _> = world
            .meshes
            .iter()
            .enumerate()
            .map(|(slot, asset)| (asset.key.as_str(), slot))
            .collect();
        let texture_slots: BTreeMap<_, _> = world
            .textures
            .iter()
            .enumerate()
            .map(|(slot, asset)| (asset.key.as_str(), slot))
            .collect();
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
            let result = inputs.add_object(
                store,
                binding,
                ObjectDefinition::project(view),
                &mesh_slots,
                &texture_slots,
            );
            result.map_err(|error| inputs.context(binding, error))?;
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
        meshes: &BTreeMap<&str, usize>,
        textures: &BTreeMap<&str, usize>,
    ) -> Result<(), String> {
        let definition = definition?;
        let geometry = match definition.geometry {
            ObjectGeometry::Primitive { primitive } => PreparedGeometry::Primitive(primitive),
            ObjectGeometry::Mesh { key } => {
                let slot = *meshes
                    .get(key)
                    .ok_or_else(|| format!("no mesh descriptor for VFS resource {key}"))?;
                self.mesh_sources.entry(slot).or_insert(binding);
                PreparedGeometry::Mesh(u32::try_from(slot).map_err(|_| "mesh slot exceeds u32")?)
            }
        };
        let mut material = |reference: ReferenceView<'_>| {
            let key = reference.key();
            if let Entry::Vacant(entry) = self.materials.entry(key.clone()) {
                let recipe = material_input(self.world, store, reference, textures)?;
                for slot in recipe.textures.into_iter().flatten() {
                    self.texture_sources.entry(slot as usize).or_insert(binding);
                }
                entry.insert(recipe);
            }
            Ok::<_, String>(key)
        };
        let stock = material(definition.material)?;
        let tiers = definition
            .tiers
            .into_iter()
            .map(|(level, reference)| Ok((level, material(reference)?)))
            .collect::<Result<_, String>>()?;
        self.objects.insert(
            binding.definition.clone(),
            ObjectInput {
                geometry,
                stock,
                tiers,
            },
        );
        Ok(())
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
        let mut hash = blake3::Hasher::new_derive_key("mundus.records/native-catalog/v4");
        serde_json::to_writer(&mut hash, &(&self.objects, &self.materials, &self.layouts))
            .map_err(|error| error.to_string())?;
        Ok(*hash.finalize().as_bytes())
    }

    pub fn build(
        self,
        assets: &mundus_vfs::Vfs,
        previous: Option<&NativeCatalog>,
    ) -> Result<NativeCatalog, String> {
        NativeCatalog::from_inputs(self, assets, previous)
    }
}

fn material_input(
    world: &WorldIndex,
    store: &RecordStore,
    reference: ReferenceView<'_>,
    texture_slots: &BTreeMap<&str, usize>,
) -> Result<MaterialInput, String> {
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
    let mut textures = [None; 3];
    for (index, (link, role)) in links.into_iter().zip(ROLES).enumerate() {
        if let Some(link) = link {
            let target = link.key();
            let view = store
                .view_reference(link)
                .ok_or_else(|| format!("{key}: required texture {target} is missing"))?;
            let asset = Texture::project(view).map_err(|error| format!("{target}: {error}"))?;
            if asset.interpretation != role {
                return Err(format!(
                    "{key}: {target} ({}) is not a {role:?} texture",
                    asset.payload
                ));
            }
            let slot = *texture_slots.get(asset.payload).ok_or_else(|| {
                format!(
                    "{key}: {target} has no texture descriptor for VFS resource {}",
                    asset.payload
                )
            })?;
            let descriptor = &world.textures[slot];
            if descriptor.format != role {
                return Err(format!(
                    "{key}: {target} ({}) expects {role:?}, world descriptor layout format is {:?}",
                    asset.payload, descriptor.format
                ));
            }
            textures[index] = Some(u32::try_from(slot).map_err(|_| "texture slot exceeds u32")?);
        }
    }
    Ok(MaterialInput {
        color: material.color,
        alpha: material.alpha,
        textures,
    })
}
