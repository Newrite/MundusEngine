use super::{
    BTreeMap, BTreeSet, BoundMaterial, LodMaterial, PreparedGeometry, PreparedMaterial,
    PreparedObject, ResourceFingerprint, SurfaceTable, TextureVersion, WorldIndex,
};
use mundus_records::{LocalId, PackageId, RecordKey};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

const VERSION: u32 = 3;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Prepared {
    version: u32,
    packages: Vec<PackageId>,
    recipes: Vec<LodMaterial>,
    materials: Vec<(Key, u32)>,
    objects: Vec<ObjectRow>,
    textures: Vec<(u32, TextureVersion)>,
    meshes: Vec<(u32, u64, [u8; 32])>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ObjectRow {
    key: Key,
    geometry: PreparedGeometry,
    material: u32,
    tiers: Vec<(u32, u32)>,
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

impl SurfaceTable {
    pub fn encode(&self) -> Result<Vec<u8>, String> {
        let materials: BTreeMap<_, _> = self
            .definitions
            .values()
            .flat_map(|object| std::iter::once(&object.material).chain(object.tiers.values()))
            .map(|material| (&material.key, &material.recipe))
            .collect();
        let packages: Vec<_> = materials
            .keys()
            .copied()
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
                    geometry: object.geometry,
                    material: narrow(indices[&object.material.key])?,
                    tiers,
                })
            })
            .collect::<Result<_, String>>()?;
        let mut recipes = Vec::new();
        let mut recipe_slots = BTreeMap::new();
        let materials = materials
            .into_iter()
            .map(|(key, recipe)| {
                let slot = *recipe_slots.entry(Arc::as_ptr(recipe)).or_insert_with(|| {
                    let slot = recipes.len();
                    recipes.push(recipe.surface().clone());
                    slot
                });
                Ok((prepared_key(key, &packages)?, narrow(slot)?))
            })
            .collect::<Result<_, String>>()?;
        let textures = self
            .texture_versions()
            .map(|(slot, version)| Ok((narrow(slot)?, version)))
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
            textures,
            meshes,
        })
        .map_err(|error| error.to_string())
    }

    /// Decode checked bytes from the derived store. The caller validates their
    /// receipt against the effective native winners and physical asset inputs.
    pub fn decode(bytes: &[u8], world: &WorldIndex) -> Result<Self, String> {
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
        for (slot, version) in prepared.textures {
            let slot = slot as usize;
            if world
                .textures
                .get(slot)
                .and_then(|texture| texture.layout())
                .is_none_or(|layout| layout.byte_len() != version.len)
                || table.texture_versions.insert(slot, version).is_some()
            {
                return Err("invalid or duplicate prepared texture slot".into());
            }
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
        let texture_slots: BTreeMap<_, _> = world
            .textures
            .iter()
            .enumerate()
            .map(|(slot, asset)| (asset.id.as_str(), slot))
            .collect();
        let mut used_textures = BTreeSet::new();
        let recipes = prepared
            .recipes
            .into_iter()
            .map(|surface| {
                let textures = super::surface_texture_versions(&surface, |name| {
                    let slot = texture_slots
                        .get(name)
                        .ok_or("unknown prepared texture ID")?;
                    used_textures.insert(*slot);
                    table
                        .texture_versions
                        .get(slot)
                        .copied()
                        .ok_or_else(|| format!("missing version for prepared texture {name}"))
                })?;
                Ok(table
                    .materials
                    .intern(PreparedMaterial { surface, textures }))
            })
            .collect::<Result<Vec<_>, String>>()?;
        if used_textures.len() != table.texture_versions.len() {
            return Err("unused prepared texture slot".into());
        }
        let mut used_recipes = BTreeSet::new();
        let materials = prepared
            .materials
            .into_iter()
            .map(|(key, slot)| {
                used_recipes.insert(slot);
                Ok(BoundMaterial {
                    key: stable_key(key, &prepared.packages)?,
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

        let textures = super::texture_formats(world);
        let bindings: BTreeMap<_, _> = world
            .record_bases
            .iter()
            .map(|binding| (&binding.definition, binding))
            .collect();
        let mut used_materials = BTreeSet::new();
        let mut used_meshes = BTreeSet::new();
        let mut material_at = |slot: u32| {
            used_materials.insert(slot);
            materials
                .get(slot as usize)
                .cloned()
                .ok_or("invalid prepared material slot")
        };
        for row in prepared.objects {
            let key = stable_key(row.key, &prepared.packages)?;
            let binding = bindings
                .get(&key)
                .ok_or("unexpected prepared object definition")?;
            let mut tiers = BTreeMap::new();
            for (tier, material) in row.tiers {
                if tier == 0
                    || tiers
                        .insert(tier as usize, material_at(material)?)
                        .is_some()
                {
                    return Err("invalid or duplicate prepared material tier".into());
                }
            }
            let object = PreparedObject {
                geometry: row.geometry,
                material: material_at(row.material)?,
                tiers,
            };
            Self::validate_object(world, binding, &object, &textures)?;
            if let Some(slot) = object.geometry.mesh_slot() {
                if !table.mesh_versions.contains_key(&slot) {
                    return Err("missing prepared mesh version".into());
                }
                used_meshes.insert(slot);
            }
            if table.definitions.insert(key, Arc::new(object)).is_some() {
                return Err("duplicate prepared object definition".into());
            }
        }
        if used_materials.len() != materials.len() || used_meshes.len() != table.mesh_versions.len()
        {
            return Err("unused prepared asset binding".into());
        }
        table.bind_spatial_slots(world)?;
        Ok(table)
    }
}
