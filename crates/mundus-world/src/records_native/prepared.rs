use super::{
    BTreeMap, BTreeSet, BoundMaterial, CatalogInputs, NativeCatalog, PreparedGeometry,
    PreparedObject, PreparedPart, ResourceFingerprint, SurfaceKey, TextureVersion, WorldIndex,
    inputs::{LayoutProofs, MaterialInput, TextureSource},
    texture_version,
};
use mundus_records::{LocalId, PackageId, RecordKey};
use mundus_vfs::Vfs;
use serde::{Deserialize, Serialize};
use std::{collections::btree_map::Entry, sync::Arc};

const VERSION: u32 = 8;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Prepared {
    version: u32,
    packages: Vec<PackageId>,
    recipes: Vec<MaterialInput>,
    materials: Vec<(SurfaceEntryKey, u32)>,
    objects: Vec<ObjectRow>,
    terrain: Vec<u32>,
    textures: Vec<PreparedTexture>,
    meshes: Vec<(u32, u64, [u8; 32])>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum PreparedTexture {
    Fixed(u32, TextureVersion),
    Managed(super::inputs::ManagedTexture),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ObjectRow {
    key: Key,
    parts: Vec<PartRow>,
    tiers: Vec<(u32, u32)>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PartRow {
    name: Option<String>,
    geometry: PreparedGeometry,
    material: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum SurfaceEntryKey {
    Material(Key),
    Model(Key, Option<String>),
    Object(Key, Option<String>),
}

impl SurfaceEntryKey {
    fn encode(key: &SurfaceKey, packages: &[PackageId]) -> Result<Self, String> {
        let record = prepared_key(key.record_key(), packages)?;
        Ok(match key {
            SurfaceKey::Material(_) => Self::Material(record),
            SurfaceKey::Model(_, name) => Self::Model(record, name.clone()),
            SurfaceKey::Object(_, name) => Self::Object(record, name.clone()),
        })
    }

    fn decode(self, packages: &[PackageId]) -> Result<SurfaceKey, String> {
        Ok(match self {
            Self::Material(key) => SurfaceKey::Material(stable_key(key, packages)?),
            Self::Model(key, name) => SurfaceKey::Model(stable_key(key, packages)?, name),
            Self::Object(key, name) => SurfaceKey::Object(stable_key(key, packages)?, name),
        })
    }
}

// Package table position and LocalId. Mesh slots refer to the canonical index;
// recipe and material positions are local to the prepared product.
#[derive(Serialize, Deserialize)]
struct Key(u32, u32);

fn narrow(value: usize) -> Result<u32, String> {
    u32::try_from(value).map_err(|_| "prepared definition index exceeds u32".into())
}

fn prepared_key(key: &RecordKey, packages: &[PackageId]) -> Result<Key, String> {
    let package = packages
        .binary_search(key.origin())
        .map_err(|_| format!("undeclared definition package {}", key.origin()))?;
    Ok(Key(narrow(package)?, key.local().get()))
}

fn stable_key(key: Key, packages: &[PackageId]) -> Result<RecordKey, String> {
    let package = packages
        .get(key.0 as usize)
        .ok_or("invalid definition package slot")?;
    let local = LocalId::new(key.1).ok_or("invalid definition local ID")?;
    Ok(RecordKey::new(package.clone(), local))
}

impl NativeCatalog {
    /// Encode a standalone copy tied to this catalogue's exact physical backing.
    pub fn encode(&self) -> Result<Vec<u8>, String> {
        self.encode_product(None)
    }

    fn encode_product(&self, inputs: Option<&CatalogInputs<'_>>) -> Result<Vec<u8>, String> {
        let materials: BTreeMap<_, _> = self
            .definitions
            .values()
            .flat_map(|object| {
                object
                    .parts
                    .iter()
                    .map(|part| &part.material)
                    .chain(object.tiers.values())
            })
            .chain(self.terrain_materials.values())
            .map(|material| (&material.key, &material.recipe))
            .collect();
        let packages: Vec<_> = materials
            .keys()
            .map(|key| key.record_key())
            .chain(self.definitions.keys())
            .map(|key| key.origin().clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let indices: BTreeMap<_, _> = materials.keys().copied().zip(0..).collect();
        let objects = self
            .definitions
            .iter()
            .map(|(key, object)| {
                let tiers = object
                    .tiers
                    .iter()
                    .map(|(&tier, material)| Ok((narrow(tier)?, narrow(indices[&material.key])?)))
                    .collect::<Result<_, String>>()?;
                Ok(ObjectRow {
                    key: prepared_key(key, &packages)?,
                    parts: object
                        .parts
                        .iter()
                        .map(|part| {
                            Ok(PartRow {
                                name: part.name.clone(),
                                geometry: part.geometry,
                                material: narrow(indices[&part.material.key])?,
                            })
                        })
                        .collect::<Result<_, String>>()?,
                    tiers,
                })
            })
            .collect::<Result<_, String>>()?;
        let terrain = self
            .terrain_materials
            .values()
            .map(|material| narrow(indices[&material.key]))
            .collect::<Result<_, String>>()?;
        let mut recipes = Vec::new();
        let mut recipe_slots = BTreeMap::new();
        let mut textures = Vec::new();
        let mut texture_slots = BTreeMap::new();
        let materials = materials
            .into_iter()
            .map(|(key, recipe)| {
                let sources = match inputs {
                    Some(inputs) => inputs
                        .materials
                        .get(key)
                        .ok_or("prepared material is absent from the accepted inputs")?
                        .map_textures(|texture| texture.source.clone()),
                    None => recipe
                        .input()
                        .map_textures(|slot| TextureSource::Fixed(*slot)),
                };
                let mut mapped = [None; 3];
                for (target, source) in mapped.iter_mut().zip(sources.textures.into_iter()) {
                    let Some(source) = source else { continue };
                    let slot = match texture_slots.entry(source) {
                        Entry::Occupied(entry) => *entry.get(),
                        Entry::Vacant(entry) => {
                            let slot = narrow(textures.len())?;
                            textures.push(match entry.key() {
                                TextureSource::Fixed(slot) => PreparedTexture::Fixed(
                                    *slot,
                                    self.texture_versions[&(*slot as usize)],
                                ),
                                TextureSource::Managed(source) => {
                                    PreparedTexture::Managed(source.clone())
                                }
                            });
                            *entry.insert(slot)
                        }
                    };
                    *target = Some(slot);
                }
                let slot = *recipe_slots
                    .entry((Arc::as_ptr(recipe), mapped))
                    .or_insert_with(|| {
                        let slot = recipes.len();
                        recipes.push(MaterialInput {
                            textures: mapped,
                            ..recipe.input()
                        });
                        slot
                    });
                Ok((SurfaceEntryKey::encode(key, &packages)?, narrow(slot)?))
            })
            .collect::<Result<_, String>>()?;
        let meshes = self
            .mesh_versions()
            .map(|(slot, version)| Ok((narrow(slot)?, version.len, version.digest)))
            .collect::<Result<_, String>>()?;
        serde_json::to_vec(&Prepared {
            version: VERSION,
            packages,
            recipes,
            materials,
            objects,
            terrain,
            textures,
            meshes,
        })
        .map_err(|error| error.to_string())
    }

    /// Decode checked bytes from the derived store. The caller validates their
    /// receipt against the effective native winners and physical asset inputs.
    pub fn decode(bytes: &[u8], world: &WorldIndex) -> Result<Self, String> {
        Self::decode_product(bytes, world, None)
    }

    fn decode_product(
        bytes: &[u8],
        world: &WorldIndex,
        managed: Option<(&CatalogInputs<'_>, &Vfs)>,
    ) -> Result<Self, String> {
        let prepared: Prepared =
            serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
        if prepared.version != VERSION {
            return Err(format!(
                "unsupported prepared native definition version {}",
                prepared.version
            ));
        }
        if prepared.packages.windows(2).any(|pair| pair[0] >= pair[1]) {
            return Err("duplicate or unordered prepared definition package slot".into());
        }
        let mut table = Self::default();
        let mut texture_slots = Vec::with_capacity(prepared.textures.len());
        let mut texture_sources = BTreeSet::new();
        let mut managed_versions = BTreeMap::new();
        for texture in prepared.textures {
            let (source, slot, version) = match texture {
                PreparedTexture::Fixed(slot, version) => {
                    if let Some((inputs, _)) = managed
                        && !inputs.is_fixed_texture(slot as usize)
                    {
                        return Err("unknown fixed texture selector".into());
                    }
                    (TextureSource::Fixed(slot), slot, version)
                }
                PreparedTexture::Managed(source) => {
                    let (inputs, assets) =
                        managed.ok_or("managed textures need accepted bindings")?;
                    let slot = *inputs
                        .managed_textures
                        .get(&source)
                        .ok_or("unknown managed texture selector")?;
                    let version = match managed_versions.entry(slot) {
                        Entry::Occupied(entry) => *entry.get(),
                        Entry::Vacant(entry) => {
                            *entry.insert(texture_version(world, assets, slot as usize)?)
                        }
                    };
                    (TextureSource::Managed(source), slot, version)
                }
            };
            if !texture_sources.insert(source) {
                return Err("duplicate prepared texture source".into());
            }
            texture_slots.push(slot);
            let slot = slot as usize;
            if world
                .textures
                .get(slot)
                .and_then(|texture| texture.layout())
                .is_none_or(|layout| layout.byte_len() != version.len)
                || table
                    .texture_versions
                    .insert(slot, version)
                    .is_some_and(|prior| prior != version)
            {
                return Err("invalid or duplicate prepared texture slot".into());
            }
        }
        if let Some((inputs, _)) = managed
            && texture_sources.len() != inputs.fixed_textures.len() + inputs.managed_textures.len()
        {
            return Err("prepared texture selectors differ from the accepted layout".into());
        }
        for (slot, len, digest) in prepared.meshes {
            let slot = slot as usize;
            if world.meshes.get(slot).and_then(|mesh| mesh.byte_len()) != Some(len)
                || table
                    .mesh_versions
                    .insert(slot, ResourceFingerprint { len, digest })
                    .is_some()
            {
                return Err("invalid or duplicate prepared mesh slot".into());
            }
        }
        let mut used_textures = BTreeSet::new();
        let recipes = prepared
            .recipes
            .into_iter()
            .map(|mut input| {
                for slot in input.textures.iter_mut().flatten() {
                    used_textures.insert(*slot);
                    *slot = *texture_slots
                        .get(*slot as usize)
                        .ok_or("invalid prepared texture selector")?;
                }
                Ok(table
                    .materials
                    .intern(input.prepare(world, &table.texture_versions)?))
            })
            .collect::<Result<Vec<_>, String>>()?;
        if used_textures.len() != texture_slots.len() {
            return Err("unused prepared texture slot".into());
        }
        let mut used_recipes = BTreeSet::new();
        let materials = prepared
            .materials
            .into_iter()
            .map(|(key, slot)| {
                used_recipes.insert(slot);
                Ok(BoundMaterial {
                    key: key.decode(&prepared.packages)?,
                    recipe: recipes
                        .get(slot as usize)
                        .ok_or("invalid prepared recipe slot")?
                        .clone(),
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        if used_recipes.len() != recipes.len() {
            return Err("unused prepared material recipe".into());
        }
        if materials.windows(2).any(|pair| pair[0].key >= pair[1].key) {
            return Err("duplicate or unordered prepared material ID".into());
        }

        let mut used_materials = BTreeSet::new();
        let mut used_meshes = BTreeSet::new();
        let mut material_at = |slot: u32| {
            used_materials.insert(slot);
            materials
                .get(slot as usize)
                .cloned()
                .ok_or("invalid prepared material slot")
        };
        for slot in prepared.terrain {
            let material = material_at(slot)?;
            let SurfaceKey::Material(key) = &material.key else {
                return Err("invalid prepared terrain material key".into());
            };
            let recipe = material.recipe.surface();
            if !recipe.alpha.is_opaque()
                || recipe.base_color_texture.is_some()
                || recipe.normal_texture.is_some()
                || recipe.metallic_roughness_texture.is_some()
                || table
                    .terrain_materials
                    .insert(key.clone(), material)
                    .is_some()
            {
                return Err("invalid or duplicate prepared terrain material".into());
            }
        }
        if let Some((inputs, _)) = managed {
            if !table
                .terrain_materials
                .keys()
                .eq(inputs.terrain_materials.iter())
            {
                return Err("prepared terrain material roots differ from accepted inputs".into());
            }
            if table.terrain_materials.values().any(|material| {
                inputs
                    .materials
                    .get(&material.key)
                    .is_none_or(|input| input.color != material.recipe.surface().color)
            }) {
                return Err("prepared terrain material colors differ from accepted inputs".into());
            }
        }
        for row in prepared.objects {
            let key = stable_key(row.key, &prepared.packages)?;
            let mut tiers = BTreeMap::new();
            for (tier, material) in row.tiers {
                let material = material_at(material)?;
                if tier == 0
                    || !matches!(material.key, SurfaceKey::Material(_))
                    || tiers.insert(tier as usize, material).is_some()
                {
                    return Err("invalid or duplicate prepared material tier".into());
                }
            }
            let object = PreparedObject {
                parts: row
                    .parts
                    .into_iter()
                    .map(|part| {
                        if let Some(slot) = part.geometry.mesh_slot() {
                            if !table.mesh_versions.contains_key(&slot) {
                                return Err("missing prepared mesh version".into());
                            }
                            used_meshes.insert(slot);
                        }
                        let material = material_at(part.material)?;
                        match &material.key {
                            SurfaceKey::Object(object, name)
                                if object != &key || name != &part.name =>
                            {
                                return Err(
                                    "slot override does not belong to its prepared object part"
                                        .into(),
                                );
                            }
                            SurfaceKey::Model(_, name) if name != &part.name => {
                                return Err(
                                    "model surface does not belong to its prepared slot".into()
                                );
                            }
                            _ => {}
                        }
                        Ok(PreparedPart {
                            name: part.name,
                            geometry: part.geometry,
                            material,
                        })
                    })
                    .collect::<Result<_, String>>()?,
                tiers,
            };
            if table.definitions.insert(key, Arc::new(object)).is_some() {
                return Err("duplicate prepared object definition".into());
            }
        }
        if used_materials.len() != materials.len() || used_meshes.len() != table.mesh_versions.len()
        {
            return Err("unused prepared asset binding".into());
        }
        table.bind_spatial_slots(world, |binding, error| {
            format!(
                "{} base {} ({}): {error}",
                world.id, binding.id, binding.definition
            )
        })?;
        table.layouts = LayoutProofs::read(
            world,
            table.mesh_versions.keys().copied(),
            table.texture_versions.keys().copied(),
        )?;
        Ok(table)
    }
}

impl CatalogInputs<'_> {
    /// Persist the recipe structure while leaving managed backing to admission.
    pub fn encode_product(&self, catalog: &NativeCatalog) -> Result<Vec<u8>, String> {
        catalog.encode_product(Some(self))
    }

    /// Bind cached recipes to the managed descriptors selected by this profile.
    pub fn decode_product(&self, assets: &Vfs, bytes: &[u8]) -> Result<NativeCatalog, String> {
        NativeCatalog::decode_product(bytes, self.world, Some((self, assets)))
    }

    pub fn is_fixed_texture(&self, slot: usize) -> bool {
        self.fixed_textures.contains(&slot)
    }
}
