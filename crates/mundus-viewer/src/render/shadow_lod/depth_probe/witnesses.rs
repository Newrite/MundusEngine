//! Capture-only identity join. Unknown casters remain explicit in the saved ledger.
use crate::{Pilot, geometry::handle_text, terrain::TerrainStream, texture::TextureStream};
use bevy::{math::Affine3A, pbr::StaticMeshInstances, prelude::*, render::MainWorld};
use serde::Serialize;
use std::{collections::HashMap, path::PathBuf};

#[derive(Resource, Default)]
pub(crate) struct Snapshot {
    target: Option<(u64, PathBuf)>,
    owner: Option<(Entity, Entity)>,
    keys: HashMap<Entity, (AssetId<Mesh>, String)>,
}

#[derive(Serialize)]
pub(crate) struct Member {
    kind: &'static str,
    key: Option<String>,
    source: String,
    effective: String,
    instances: u32,
    mask: bool,
}

fn add_pose(hash: &mut blake3::Hasher, pose: Affine3A) {
    for value in pose.to_cols_array() {
        hash.update(&value.to_bits().to_le_bytes());
    }
}

impl Snapshot {
    pub(super) fn capture<'a>(
        &mut self,
        row: u64,
        path: PathBuf,
        owner: Option<(Entity, Entity)>,
        main: &MainWorld,
        groups: impl Iterator<
            Item = (
                Entity,
                &'a GlobalTransform,
                &'a StaticMeshInstances,
                &'a Mesh3d,
                &'a MeshMaterial3d<StandardMaterial>,
            ),
        >,
        global: impl Fn(Entity) -> Option<GlobalTransform>,
    ) {
        self.target = Some((row, path));
        self.owner = owner;
        self.keys.clear();
        let textures = main
            .resource::<TextureStream>()
            .shadow_resident_mips()
            .map(|(image, asset, mip)| (image, (asset.to_owned(), mip)))
            .collect::<HashMap<_, _>>();
        let materials = main.resource::<Assets<StandardMaterial>>();
        let mut material_keys = HashMap::new();
        for (entity, world, group, mesh, material) in groups {
            let key = material_keys.entry(material.id()).or_insert_with(|| {
                let m = materials.get(material.id())?;
                let texture = match &m.base_color_texture {
                    None => "none".to_owned(),
                    Some(handle) => {
                        let (asset, mip) = textures.get(&handle.id())?;
                        format!("{asset}@{mip}")
                    }
                };
                Some(format!(
                    "{:?}|{:?}|{:?}|{:?}|{texture}",
                    m.alpha_mode,
                    m.base_color.to_linear().alpha.to_bits(),
                    m.uv_transform.to_cols_array().map(f32::to_bits),
                    m.base_color_channel
                ))
            });
            let Some(key) = key else { continue };
            let mut hash = blake3::Hasher::new();
            hash.update(key.as_bytes());
            add_pose(&mut hash, world.affine());
            for &pose in group.transforms() {
                add_pose(&mut hash, pose);
            }
            self.keys
                .insert(entity, (mesh.id(), hash.finalize().to_hex().to_string()));
        }
        let terrain = main.resource::<TerrainStream>();
        for (entity, mesh, key) in terrain.shadow_witnesses(&main.resource::<Pilot>().space) {
            if let Some(world) = global(entity) {
                let mut hash = blake3::Hasher::new();
                hash.update(key.as_bytes());
                add_pose(&mut hash, world.affine());
                self.keys.insert(
                    entity,
                    (mesh, format!("terrain:{key}:{}", hash.finalize().to_hex())),
                );
            }
        }
    }

    pub(crate) fn active(&self, row: u64, view: bevy::render::view::RetainedViewEntity) -> bool {
        self.target
            .as_ref()
            .is_some_and(|(target, _)| *target == row)
            && self
                .owner
                .is_some_and(|(main, sun)| super::super::owned_fourth_cascade(view, main, sun))
    }

    pub(crate) fn member(
        &self,
        kind: &'static str,
        entity: Entity,
        source: AssetId<Mesh>,
        effective: AssetId<Mesh>,
        instances: u32,
        mask: bool,
    ) -> Member {
        Member {
            kind,
            key: self
                .keys
                .get(&entity)
                .filter(|(mesh, _)| *mesh == source)
                .map(|(_, k)| k.clone()),
            source: handle_text(source),
            effective: handle_text(effective),
            instances,
            mask,
        }
    }

    pub(crate) fn save(&mut self, row: u64, members: Vec<Member>, direct_batches: [u64; 2]) {
        let Some((target, path)) = self.target.take() else {
            return;
        };
        assert_eq!(target, row);
        self.keys.clear();
        bevy::tasks::AsyncComputeTaskPool::get()
            .spawn(async move {
                let write = || -> std::io::Result<()> {
                    let file = std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&path)?;
                    let mut file = std::io::BufWriter::new(file);
                    serde_json::to_writer(&mut file, &(row, direct_batches, members))?;
                    std::io::Write::flush(&mut file)
                };
                match write() {
                    Ok(()) => info!("c3_still_casters_saved flight_row={row}"),
                    Err(e) => error!("c3_still_casters_failed flight_row={row} {e}"),
                }
            })
            .detach();
    }
}

#[test]
fn ordered_pose_content_distinguishes_same_count_and_parent_motion() {
    fn digest(parent: Affine3A, poses: &[Affine3A]) -> blake3::Hash {
        let mut hash = blake3::Hasher::new();
        add_pose(&mut hash, parent);
        for pose in poses {
            add_pose(&mut hash, *pose);
        }
        hash.finalize()
    }
    let a = Affine3A::IDENTITY;
    let b = Affine3A::from_translation(Vec3::X);
    assert_ne!(digest(a, &[a, b]), digest(a, &[b, a]));
    assert_ne!(digest(a, &[a, b]), digest(b, &[a, b]));
    assert_eq!(digest(a, &[a, b]), digest(a, &[a, b]));
}
