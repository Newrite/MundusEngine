use super::{
    BTreeMap, BTreeSet, BoundMaterial, LodMaterial, PreparedMaterial, SurfaceTable, TextureVersion,
    WorldIndex,
};
use mundus_records::{LocalId, PackageId, RecordKey};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

const VERSION: u32 = 2;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Prepared {
    version: u32,
    packages: Vec<PackageId>,
    recipes: Vec<LodMaterial>,
    materials: Vec<(Key, u32)>,
    bases: Vec<(u32, Vec<(u32, u32)>)>,
    exports: Vec<(Key, u32)>,
    textures: Vec<(u32, TextureVersion)>,
}

// Package table position and LocalId wire value. Section and material positions
// are separate indices belonging only to this prepared projection.
#[derive(Serialize, Deserialize)]
struct Key(u32, u32);

fn narrow(value: usize) -> Result<u32, String> {
    u32::try_from(value).map_err(|_| "prepared surface index exceeds u32".into())
}

fn prepared_key(key: &RecordKey, packages: &[PackageId]) -> Result<Key, String> {
    let package = packages
        .binary_search(key.origin())
        .map_err(|_| format!("undeclared surface package {}", key.origin()))?;
    Ok(Key(narrow(package)?, key.local().get()))
}

fn stable_key(key: Key, packages: &[PackageId]) -> Result<RecordKey, String> {
    let package = packages
        .get(key.0 as usize)
        .ok_or("invalid surface package slot")?;
    let local = LocalId::new(key.1).ok_or("invalid surface local ID")?;
    Ok(RecordKey::new(package.clone(), local))
}

impl SurfaceTable {
    pub fn encode(&self) -> Result<Vec<u8>, String> {
        let materials: BTreeMap<_, _> = self
            .bases
            .values()
            .flatten()
            .map(|(_, material)| (&material.key, &material.recipe))
            .collect();
        let packages: Vec<_> = materials
            .keys()
            .copied()
            .chain(self.exported_bases.keys())
            .map(|key| key.origin().clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let indices: BTreeMap<_, _> = materials.keys().copied().zip(0..).collect();
        let bases = self
            .bases
            .iter()
            .map(|(&slot, tiers)| {
                let tiers = tiers
                    .iter()
                    .map(|(&tier, material)| Ok((narrow(tier)?, narrow(indices[&material.key])?)))
                    .collect::<Result<_, String>>()?;
                Ok((narrow(slot)?, tiers))
            })
            .collect::<Result<_, String>>()?;
        let exports = self
            .exported_bases
            .iter()
            .map(|(key, &slot)| Ok((prepared_key(key, &packages)?, narrow(slot)?)))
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
        serde_json::to_vec(&Prepared {
            version: VERSION,
            packages,
            recipes,
            materials,
            bases,
            exports,
            textures,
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
                "unsupported prepared surface version {}",
                prepared.version
            ));
        }
        if prepared.packages.windows(2).any(|pair| pair[0] >= pair[1]) {
            return Err("duplicate or unordered prepared surface package slot".into());
        }
        let mut table = Self::default();
        for (slot, version) in prepared.textures {
            let slot = slot as usize;
            if slot >= world.textures.len()
                || table.texture_versions.insert(slot, version).is_some()
            {
                return Err("invalid or duplicate prepared texture slot".into());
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
        let materials = prepared
            .materials
            .into_iter()
            .map(|(key, slot)| {
                Ok(BoundMaterial {
                    key: stable_key(key, &prepared.packages)?,
                    recipe: recipes
                        .get(slot as usize)
                        .ok_or("invalid prepared recipe slot")?
                        .clone(),
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        if materials.windows(2).any(|pair| pair[0].key >= pair[1].key) {
            return Err("duplicate or unordered prepared material ID".into());
        }

        let mut claimed = BTreeSet::new();
        for (key, slot) in prepared.exports {
            let slot = slot as usize;
            if slot >= world.base_objects.len()
                || !claimed.insert(slot)
                || table
                    .exported_bases
                    .insert(stable_key(key, &prepared.packages)?, slot)
                    .is_some()
            {
                return Err("invalid or duplicate prepared base export".into());
            }
        }
        let textures = super::texture_formats(world);
        let meshes: BTreeMap<_, _> = world
            .meshes
            .iter()
            .map(|mesh| (mesh.id.as_str(), mesh))
            .collect();
        for (slot, bindings) in prepared.bases {
            let slot = slot as usize;
            if !claimed.contains(&slot) || bindings.is_empty() {
                return Err("prepared material binding needs a known base export".into());
            }
            let mut tiers = BTreeMap::new();
            for (tier, material) in bindings {
                let material = materials
                    .get(material as usize)
                    .ok_or("invalid prepared material slot")?;
                if tiers.insert(tier as usize, material.clone()).is_some() {
                    return Err("duplicate prepared material tier".into());
                }
            }
            let base = super::project_base(&world.base_objects[slot], &tiers);
            let mesh = match &base.geometry {
                crate::BaseGeometry::Primitive { .. } => None,
                crate::BaseGeometry::Mesh { mesh } => meshes.get(mesh.as_str()).copied(),
            };
            super::validate_base_materials(&base, mesh, &textures)
                .map_err(|error| error.to_string())?;
            if table.bases.insert(slot, tiers).is_some() {
                return Err("duplicate prepared material base".into());
            }
        }
        Ok(table)
    }
}
