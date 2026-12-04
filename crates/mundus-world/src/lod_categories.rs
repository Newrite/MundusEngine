//! Authored mesh categories that view policies can use independently.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io;

use serde::{Deserialize, Serialize};

use crate::{
    BaseGeometry, NativeWorld, Record, WorldError, decode, invalid, resource_io,
    resource_validation, validate_id,
};

#[derive(Debug)]
pub struct LodCategories(BTreeMap<String, LodCategory>);

#[derive(Debug)]
pub struct LodCategory {
    mesh_slots: Vec<usize>,
    base_ids: Vec<String>,
}

impl LodCategory {
    /// Mesh slots in the exact world index used to resolve this category.
    pub fn mesh_slots(&self) -> &[usize] {
        &self.mesh_slots
    }

    /// Effective base records using any mesh in this category, ordered by ID.
    pub fn base_ids(&self) -> &[String] {
        &self.base_ids
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CategoryRecord {
    id: String,
    mesh_ids: Vec<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CategoriesRecord {
    version: u32,
    world: String,
    categories: Vec<CategoryRecord>,
}

impl Record for CategoriesRecord {
    const CURRENT_VERSION: u32 = 1;
    const NAME: &'static str = "LOD categories";

    fn version(&self) -> u32 {
        self.version
    }
}

impl LodCategories {
    pub fn key(world: &str) -> String {
        format!("lod-categories/{world}.json")
    }

    pub fn read(
        world: &NativeWorld,
        read: impl FnMut(&str) -> io::Result<Vec<u8>>,
    ) -> Result<Option<Self>, WorldError> {
        Ok(Self::read_record(world, read)?.map(|(resolved, _)| resolved))
    }

    pub(crate) fn read_record(
        world: &NativeWorld,
        mut read: impl FnMut(&str) -> io::Result<Vec<u8>>,
    ) -> Result<Option<(Self, Vec<u8>)>, WorldError> {
        let key = Self::key(&world.id);
        let bytes = match read(&key) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(resource_io(&key, error)),
        };
        let categories =
            Self::from_bytes(world, &bytes).map_err(|error| resource_validation(&key, error))?;
        Ok(Some((categories, bytes)))
    }

    pub fn from_bytes(world: &NativeWorld, bytes: &[u8]) -> Result<Self, WorldError> {
        let record: CategoriesRecord = decode(bytes)?;
        if record.world != world.id || record.categories.is_empty() {
            return Err(invalid(format!(
                "expected LOD categories for world {}",
                world.id
            )));
        }

        let authored_count = world.header().meshes.len();
        let slots: HashMap<_, _> = world
            .meshes()
            .iter()
            .enumerate()
            .map(|(slot, mesh)| (mesh.id.as_str(), slot))
            .collect();
        let mut bases = vec![Vec::new(); authored_count];
        let mut variants = vec![BTreeSet::new(); authored_count];
        for (base, render) in world.bases().iter().zip(world.render_bases()) {
            if let BaseGeometry::Mesh { mesh } = &base.geometry
                && let BaseGeometry::Mesh { mesh: render_mesh } = &render.geometry
            {
                let slot = slots[mesh.as_str()];
                bases[slot].push(&base.id);
                if render_mesh != mesh {
                    variants[slot].insert(slots[render_mesh.as_str()]);
                }
            }
        }

        let mut categories = BTreeMap::new();
        for category in record.categories {
            validate_id(&category.id)?;
            if category.mesh_ids.is_empty() || categories.contains_key(&category.id) {
                return Err(invalid(format!(
                    "empty or duplicate LOD category {}",
                    category.id
                )));
            }

            let mut seen = HashSet::with_capacity(category.mesh_ids.len());
            let mut mesh_slots = Vec::with_capacity(category.mesh_ids.len());
            for mesh in &category.mesh_ids {
                let slot = slots
                    .get(mesh.as_str())
                    .copied()
                    .filter(|&slot| slot < authored_count)
                    .ok_or_else(|| {
                        invalid(format!(
                            "LOD category {} references unknown mesh {mesh}",
                            category.id
                        ))
                    })?;
                if !seen.insert(slot) {
                    return Err(invalid(format!(
                        "LOD category {} repeats mesh {mesh}",
                        category.id
                    )));
                }
                mesh_slots.push(slot);
            }
            let mut base_ids: Vec<_> = mesh_slots
                .iter()
                .flat_map(|&slot| &bases[slot])
                .map(|&id| id.clone())
                .collect();
            base_ids.sort_unstable();
            let derived: Vec<_> = mesh_slots
                .iter()
                .flat_map(|&slot| &variants[slot])
                .copied()
                .collect();
            mesh_slots.extend(derived);
            mesh_slots.sort_unstable();
            mesh_slots.dedup();
            categories.insert(
                category.id,
                LodCategory {
                    mesh_slots,
                    base_ids,
                },
            );
        }
        Ok(Self(categories))
    }

    pub fn category(&self, id: &str) -> Option<&LodCategory> {
        self.0.get(id)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use mundus_vfs::{Mount, Vfs};
    use serde_json::json;

    use super::*;
    use crate::{CookOptions, RenderVariant, WORLD_INDEX_KEY, WorldIndex};

    mod portal_lab_records {
        use crate as mundus_world;
        include!("../examples/support/portal_lab.rs");
    }

    const CATEGORIES: &[u8] = br#"{
        "version":1,"world":"portal-lab","categories":[
            {"id":"large-detail","mesh_ids":["sculpture"]},
            {"id":"all-detail","mesh_ids":["obelisk","sculpture"]}
        ]
    }"#;

    #[test]
    fn resolves_explicit_mesh_categories_and_effective_base_aliases() {
        let assets = portal_lab_assets();
        let mut world = WorldIndex::from_bytes(&assets.read(WORLD_INDEX_KEY).unwrap()).unwrap();
        let mut alias = world
            .record_bases
            .iter()
            .find(|base| base.id == "sculpture")
            .unwrap()
            .clone();
        alias.id = "different-base-name".into();
        world.record_bases.push(alias);
        let catalog = portal_lab_records::portal_lab_catalog(&world, &assets).unwrap();
        let world = NativeWorld::new(Arc::new(world), catalog).unwrap();
        let categories = LodCategories::from_bytes(&world, CATEGORIES).unwrap();
        let near = categories.category("large-detail").unwrap();
        let sculpture = world
            .meshes
            .iter()
            .position(|mesh| mesh.id == "sculpture")
            .unwrap();
        assert_eq!(near.mesh_slots(), [sculpture]);
        assert_eq!(near.base_ids(), ["different-base-name", "sculpture"]);
        assert_eq!(
            categories
                .category("all-detail")
                .unwrap()
                .mesh_slots()
                .len(),
            2
        );
        assert!(categories.category("missing-category").is_none());

        for mesh_ids in [
            json!(["sculpture", "sculpture"]),
            json!(["no-such-mesh"]),
            json!([]),
        ] {
            let mut invalid: serde_json::Value = serde_json::from_slice(CATEGORIES).unwrap();
            invalid["categories"][0]["mesh_ids"] = mesh_ids;
            assert!(
                LodCategories::from_bytes(&world, &serde_json::to_vec(&invalid).unwrap()).is_err()
            );
        }
        let mut foreign: serde_json::Value = serde_json::from_slice(CATEGORIES).unwrap();
        foreign["world"] = json!("another-world");
        assert!(LodCategories::from_bytes(&world, &serde_json::to_vec(&foreign).unwrap()).is_err());
        assert!(matches!(
            LodCategories::from_bytes(&world, br#"{"version":0}"#),
            Err(WorldError::Version {
                found: 0,
                expected: 1,
                ..
            })
        ));

        let variant = crate::MeshAsset {
            id: "generated-sculpture".into(),
            key: "derived/sculpture.mesh".into(),
            ..world.meshes()[sculpture].clone()
        };
        let variant_world = world
            .with_render_variants(vec![RenderVariant {
                bases: vec![world.base_slot("sculpture").unwrap()],
                mesh: variant,
                trimmed: true,
                opaque: None,
            }])
            .unwrap();
        let categories = LodCategories::from_bytes(&variant_world, CATEGORIES).unwrap();
        let near = categories.category("large-detail").unwrap();
        let derived = variant_world.mesh_slot("generated-sculpture").unwrap();
        assert_eq!(near.mesh_slots(), [sculpture, derived]);
        assert_eq!(near.base_ids(), ["different-base-name", "sculpture"]);
    }

    #[test]
    fn ordinary_cook_preserves_the_validated_category_record() {
        let source = portal_lab_assets();
        let key = LodCategories::key("portal-lab");
        let mut world = None;
        let mut cooked = None;
        CookOptions::default()
            .cook_to_with_catalog(
                |path| {
                    if path == key {
                        Ok(CATEGORIES.to_vec())
                    } else {
                        source.read(path)
                    }
                },
                |path, bytes| {
                    if path == key {
                        cooked = Some(bytes.to_vec());
                    }
                    if path == WORLD_INDEX_KEY {
                        world = Some(WorldIndex::from_bytes(bytes).unwrap());
                    }
                    Ok(())
                },
                |_, _| Ok(()),
                |world| portal_lab_records::portal_lab_catalog(world, &source),
            )
            .unwrap();
        let cooked = cooked.unwrap();
        assert_eq!(cooked, CATEGORIES);
        let world = Arc::new(world.unwrap());
        let catalog = portal_lab_records::portal_lab_catalog(&world, &source).unwrap();
        let world = NativeWorld::new(world, catalog).unwrap();
        let categories = LodCategories::read(&world, |read_key| {
            assert_eq!(read_key, key);
            Ok(cooked.clone())
        })
        .unwrap()
        .unwrap();
        assert_eq!(
            categories.category("large-detail").unwrap().base_ids(),
            ["sculpture"]
        );
    }

    fn portal_lab_assets() -> Vfs {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
        Vfs::new(vec![Mount::loose(&path).unwrap()])
    }
}
