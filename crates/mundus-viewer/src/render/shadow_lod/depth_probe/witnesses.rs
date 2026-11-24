//! Capture-only identity join. Unknown casters remain explicit in the saved ledger.
use crate::{Pilot, geometry::handle_text, terrain::TerrainStream, texture::TextureStream};
use bevy::{
    image::ImageSampler, math::Affine3A, pbr::StaticMeshInstances, prelude::*, render::MainWorld,
};
use serde::Serialize;
use std::{collections::HashMap, path::PathBuf};

#[derive(Resource, Default)]
pub(crate) struct Snapshot {
    target: Option<(u64, PathBuf)>,
    owner: Option<(Entity, Entity)>,
    keys: HashMap<Entity, (AssetId<Mesh>, String)>,
    single_materials: HashMap<Entity, AssetId<StandardMaterial>>,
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

fn stock_default_image(image: &Image) -> bool {
    let expected = Image::default();
    image.data == expected.data
        && image.texture_descriptor == expected.texture_descriptor
        && image.texture_view_descriptor == expected.texture_view_descriptor
        && matches!(image.sampler, ImageSampler::Default)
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
                Option<&'a StaticMeshInstances>,
                Option<&'a crate::stream::PlacementIdentity>,
                &'a Mesh3d,
                &'a MeshMaterial3d<StandardMaterial>,
            ),
        >,
        global: impl Fn(Entity) -> Option<GlobalTransform>,
    ) {
        self.target = Some((row, path));
        self.owner = owner;
        self.keys.clear();
        self.single_materials.clear();
        let space = &main.resource::<Pilot>().space;
        let textures = main
            .resource::<TextureStream>()
            .shadow_resident_mips()
            .map(|(image, asset, mip)| (image, (asset.to_owned(), mip)))
            .collect::<HashMap<_, _>>();
        let materials = main.resource::<Assets<StandardMaterial>>();
        let default_white = main
            .get_resource::<Assets<Image>>()
            .and_then(|images| images.get(AssetId::<Image>::default()))
            .is_some_and(stock_default_image);
        let mut material_keys = HashMap::new();
        for (entity, world, group, placement, mesh, material) in groups {
            if group.is_none() && placement.is_none_or(|p| p.space.as_ref() != space.as_str()) {
                continue;
            }
            let key = material_keys.entry(material.id()).or_insert_with(|| {
                let m = materials.get(material.id())?;
                let texture = match &m.base_color_texture {
                    None => "none".to_owned(),
                    // TextureStream binds Bevy's reserved white image while an
                    // authored tail is absent. No other untracked image qualifies.
                    Some(handle) if handle.id() == AssetId::default() && default_white => {
                        "bevy-default-white".to_owned()
                    }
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
            if let Some(group) = group {
                for &pose in group.transforms() {
                    add_pose(&mut hash, pose);
                }
                self.keys
                    .insert(entity, (mesh.id(), hash.finalize().to_hex().to_string()));
            } else if let Some(placement) = placement {
                for field in [
                    placement.space.as_ref(),
                    placement.record.id.as_str(),
                    placement.record.base.as_str(),
                ] {
                    hash.update(&(field.len() as u64).to_le_bytes());
                    hash.update(field.as_bytes());
                }
                self.keys.insert(
                    entity,
                    (mesh.id(), format!("placement:{}", hash.finalize().to_hex())),
                );
                self.single_materials.insert(entity, material.id());
            }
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

    pub(super) fn extract_partition(
        &self,
        partition: &mut super::cohort_partition::Partition,
        main: &MainWorld,
        row: u64,
    ) {
        partition.extract(main, row, &self.keys);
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

    /// The ordinary mesh phase can batch many single-placement entities into one
    /// issued draw. Resolve the specific prepared entity and stock material before
    /// admitting its authored identity and world transform.
    pub(crate) fn batch_member(
        &self,
        entity: Entity,
        source: AssetId<Mesh>,
        bound_material: Option<bevy::asset::UntypedAssetId>,
        unchanged_mesh: bool,
        mask: Option<bool>,
    ) -> Member {
        let mut member = self.member(
            "batchable",
            entity,
            source,
            source,
            1,
            mask.unwrap_or(false),
        );
        if let Some(material) = self.single_materials.get(&entity)
            && (!unchanged_mesh || bound_material != Some(material.untyped()) || mask.is_none())
        {
            member.key = None;
        }
        member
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

#[test]
fn an_ordinary_placement_requires_matching_render_mesh_and_prepared_material() {
    let mut data = Snapshot::default();
    let entity = Entity::PLACEHOLDER;
    let mesh = AssetId::<Mesh>::default();
    let material = AssetId::<StandardMaterial>::default();
    data.keys.insert(entity, (mesh, "placement:known".into()));
    data.single_materials.insert(entity, material);
    let record = |bound, undeformed, mask| data.batch_member(entity, mesh, bound, undeformed, mask);
    assert!(
        record(Some(material.untyped()), true, Some(true))
            .key
            .is_some()
    );
    assert!(record(Some(mesh.untyped()), true, Some(true)).key.is_none());
    assert!(
        record(Some(material.untyped()), false, Some(true))
            .key
            .is_none()
    );
    assert!(record(Some(material.untyped()), true, None).key.is_none());
}

#[test]
fn substituted_default_image_cannot_authenticate_an_untracked_caster() {
    let mut image = Image::default();
    assert!(stock_default_image(&image));
    image.data.as_mut().unwrap()[0] = 0;
    assert!(!stock_default_image(&image));
    let mut image = Image::default();
    image.sampler = ImageSampler::nearest();
    assert!(!stock_default_image(&image));
}
