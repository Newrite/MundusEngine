use std::collections::HashMap;
use std::error::Error;
use std::io::{self, Write};
use std::path::Path;

use mundus_vfs::Vfs;
use mundus_world::records_native::SurfaceTable;
use mundus_world::{BaseAlpha, BaseGeometry, BaseObject, WORLD_INDEX_KEY, WorldIndex};
use serde::{Deserialize, Serialize};

use super::Inputs;

const KEY: &str = "vegetation-lods/sources.json";
const VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Binding {
    base: String,
    source_mesh: String,
    product_mesh: String,
    base_material: [u8; 32],
}

impl Binding {
    pub(super) fn new(
        base: &BaseObject,
        source_mesh: &str,
        product_mesh: &str,
    ) -> Result<Self, serde_json::Error> {
        Ok(Self {
            base: base.id.clone(),
            source_mesh: source_mesh.to_owned(),
            product_mesh: product_mesh.to_owned(),
            base_material: material_stamp(base)?,
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Sources {
    version: u32,
    world: String,
    bindings: Vec<Binding>,
}

pub(super) fn stage(
    output: &Path,
    world: &str,
    bindings: Vec<Binding>,
) -> Result<(), Box<dyn Error>> {
    let record = Sources {
        version: VERSION,
        world: world.to_owned(),
        bindings,
    };
    crate::staged_file(output, KEY)?.write_all(&serde_json::to_vec(&record)?)?;
    Ok(())
}

/// Check catalog fingerprints when the game mounts additional packed inputs.
/// A stale derived binding falls back to the effective authored mesh until recook.
pub fn restore_stale(source: &Vfs) -> Result<Option<Vec<u8>>, Box<dyn Error>> {
    restore_stale_with_surfaces(source, None)
}

pub fn restore_stale_with_surfaces(
    source: &Vfs,
    surfaces: Option<&SurfaceTable>,
) -> Result<Option<Vec<u8>>, Box<dyn Error>> {
    if !source.is_packed_snapshot() {
        return Ok(None);
    }
    let bytes = match source.read(KEY) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let bindings: Sources = serde_json::from_slice(&bytes)?;
    if bindings.version != VERSION {
        return Err(format!(
            "vegetation source bindings need version {VERSION}, found {}",
            bindings.version
        )
        .into());
    }
    let mut world = WorldIndex::from_bytes(&source.read(WORLD_INDEX_KEY)?)?;
    if world.id != bindings.world {
        return Ok(None);
    }
    let meshes: HashMap<_, _> = world
        .meshes
        .iter()
        .map(|mesh| (mesh.id.as_str(), mesh))
        .collect();
    let textures: HashMap<_, _> = world
        .textures
        .iter()
        .map(|texture| (texture.id.as_str(), texture))
        .collect();
    let mut by_base: HashMap<_, _> = bindings
        .bindings
        .into_iter()
        .map(|binding| (binding.base.clone(), binding))
        .collect();
    let mut changed = false;
    for slot in 0..world.base_objects.len() {
        let base = &world.base_objects[slot];
        let Some(binding) = by_base.remove(&base.id) else {
            continue;
        };
        let BaseGeometry::Mesh { mesh } = &base.geometry else {
            continue;
        };
        if mesh != &binding.product_mesh {
            continue;
        }
        let donor = meshes
            .get(binding.source_mesh.as_str())
            .ok_or("vegetation source mesh is absent from the cooked catalog")?;
        let projected = surfaces.map(|table| table.base(slot, &world));
        let effective = projected.as_deref().unwrap_or(base);
        let current_recipe = match (
            effective.alpha,
            effective
                .base_color_texture
                .as_deref()
                .and_then(|id| textures.get(id)),
        ) {
            (BaseAlpha::Mask { cutoff }, Some(texture)) => {
                let input = Inputs {
                    mesh: donor,
                    texture,
                    cutoff,
                    allow_opaque: effective.normal_texture.is_none()
                        && effective.metallic_roughness_texture.is_none(),
                };
                Some(input.fingerprints(source)?.key(&input)?)
            }
            _ => None,
        };
        let product_current = current_recipe.is_some_and(|hash| {
            binding.product_mesh.strip_prefix("veg-")
                == Some(blake3::Hash::from_bytes(hash).to_hex().as_str())
        });
        if !product_current || material_stamp(effective)? != binding.base_material {
            let base = &mut world.base_objects[slot];
            base.geometry = BaseGeometry::Mesh {
                mesh: binding.source_mesh,
            };
            base.lod_materials.clear();
            changed = true;
        }
    }
    if !changed {
        return Ok(None);
    }
    let bytes = serde_json::to_vec(&world)?;
    WorldIndex::from_bytes(&bytes)?;
    Ok(Some(bytes))
}

fn material_stamp(base: &BaseObject) -> Result<[u8; 32], serde_json::Error> {
    Ok(*blake3::hash(&serde_json::to_vec(&base.material_at(0))?).as_bytes())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use mundus_vfs::{Mount, publish};
    use mundus_world::LodMaterial;

    use super::*;

    #[test]
    fn packed_texture_override_restores_the_authored_mesh_and_material() {
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
        let source = Vfs::new(vec![Mount::loose(&fixture).unwrap()]);
        let mut world = WorldIndex::from_bytes(&source.read(WORLD_INDEX_KEY).unwrap()).unwrap();
        let mesh = world
            .meshes
            .iter()
            .find(|mesh| mesh.id == "sculpture")
            .unwrap()
            .clone();
        let texture = world
            .textures
            .iter()
            .find(|texture| texture.id == "mosaic")
            .unwrap();
        let input = Inputs {
            mesh: &mesh,
            texture,
            cutoff: 0.5,
            allow_opaque: true,
        };
        let key = input.fingerprints(&source).unwrap().key(&input).unwrap();
        let id = format!("veg-{}", blake3::Hash::from_bytes(key).to_hex());
        let product = mundus_world::MeshAsset {
            id: id.clone(),
            key: format!("vegetation-lods/{id}.mesh"),
            ..mesh.clone()
        };
        world.meshes.push(product);

        let base = world
            .base_objects
            .iter_mut()
            .find(|base| base.id == "sculpture")
            .unwrap();
        base.alpha = BaseAlpha::Mask {
            cutoff: input.cutoff,
        };
        base.base_color_texture = Some(texture.id.clone());
        let binding = Binding::new(base, &mesh.id, &id).unwrap();
        base.geometry = BaseGeometry::Mesh { mesh: id };
        base.lod_materials.insert(
            2,
            LodMaterial {
                color: base.color,
                alpha: BaseAlpha::Opaque {},
                base_color_texture: None,
                normal_texture: None,
                metallic_roughness_texture: None,
            },
        );

        let scratch = tempfile::tempdir().unwrap();
        let loose = scratch.path().join("loose");
        let pack = scratch.path().join("packed");
        for key in [&mesh.key, &texture.key] {
            crate::staged_file(&loose, key)
                .unwrap()
                .write_all(&source.read(key).unwrap())
                .unwrap();
        }
        crate::staged_file(&loose, WORLD_INDEX_KEY)
            .unwrap()
            .write_all(&serde_json::to_vec(&world).unwrap())
            .unwrap();
        stage(&loose, &world.id, vec![binding]).unwrap();
        publish(&Vfs::new(vec![Mount::loose(&loose).unwrap()]), &pack).unwrap();
        let baseline = Mount::packed(&pack).unwrap();
        assert!(
            restore_stale(&Vfs::new(vec![baseline.clone()]))
                .unwrap()
                .is_none()
        );

        let overlay = scratch.path().join("overlay");
        let overlay_pack = scratch.path().join("packed-overlay");
        let mut changed = source.read(&texture.key).unwrap();
        changed[3] ^= 1;
        crate::staged_file(&overlay, &texture.key)
            .unwrap()
            .write_all(&changed)
            .unwrap();
        publish(
            &Vfs::new(vec![Mount::loose(&overlay).unwrap()]),
            &overlay_pack,
        )
        .unwrap();
        let effective = Vfs::new(vec![baseline, Mount::packed(&overlay_pack).unwrap()]);
        let restored =
            WorldIndex::from_bytes(&restore_stale(&effective).unwrap().unwrap()).unwrap();
        let base = restored
            .base_objects
            .iter()
            .find(|base| base.id == "sculpture")
            .unwrap();
        assert_eq!(base.geometry, BaseGeometry::Mesh { mesh: mesh.id });
        assert_eq!(base.material_at(0), base.material_at(2));
        assert!(base.lod_materials.is_empty());
    }
}
