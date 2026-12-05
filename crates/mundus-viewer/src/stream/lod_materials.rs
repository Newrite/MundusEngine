use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use bevy::{camera::primitives::Aabb, prelude::*};
use mundus_world::{BaseAlpha, BaseMaterial, BaseObject, NativeWorld};

use super::{
    DrawAsset, MaterialKey, MaterialTextures, PlacementAssets, PlacementIndex, TextureBinding,
};
use crate::{ModelSlots, geometry::Tier};

/// Assign equivalent authored surfaces the same profile identity. Mesh,
/// renderer method and spatial ownership are still checked by their owners.
pub(crate) fn lod_material_profile_ids(
    world: &NativeWorld,
    slots: &ModelSlots,
) -> HashMap<(usize, usize), usize> {
    let mut canonical = HashMap::new();
    (0..world.render_bases().len())
        .flat_map(|base| {
            world
                .draw_parts(base)
                .iter()
                .enumerate()
                .map(move |(part, surface)| ((base, part), surface))
        })
        .enumerate()
        .filter_map(|(ordinal, (draw, base))| {
            if base.lod_materials.is_empty() {
                return None;
            }
            let profile = MaterialProfileKey::new(base, slots, |color, alpha, textures| {
                MaterialKey::new(color, alpha, textures, false, [0; 3])
            });
            let id = *canonical.entry(profile).or_insert(ordinal);
            Some((draw, id))
        })
        .collect()
}

#[derive(PartialEq, Eq, Hash)]
pub(super) struct MaterialProfileKey {
    stock: MaterialKey,
    alternates: Vec<(usize, MaterialKey)>,
}

impl MaterialProfileKey {
    pub(super) fn new(
        base: &BaseObject,
        slots: &ModelSlots,
        material_key: impl Fn([f32; 3], BaseAlpha, MaterialTextures) -> MaterialKey,
    ) -> Self {
        let key = |surface: BaseMaterial<'_>| {
            let textures = MaterialTextures::for_material(surface, slots);
            material_key(surface.color, surface.alpha, textures)
        };
        let stock = key(base.material_at(0));
        let alternates = base
            .lod_materials
            .keys()
            .filter_map(|&level| {
                let material = key(base.material_at(level));
                (material != stock).then_some((level, material))
            })
            .collect();
        Self { stock, alternates }
    }
}

pub(super) struct MaterialProfile {
    base: MaterialBinding,
    alternatives: Vec<(usize, MaterialBinding)>,
}

struct MaterialBinding {
    material: Handle<StandardMaterial>,
    alpha: BaseAlpha,
    textures: MaterialTextures,
}

impl MaterialProfile {
    pub(super) fn new(
        base: &BaseObject,
        deferred: bool,
        slots: &ModelSlots,
        shared: &mut PlacementAssets,
        materials: &mut Assets<StandardMaterial>,
    ) -> Self {
        let mut binding = |level| {
            let authored = base.material_at(level);
            let textures = MaterialTextures::for_material(authored, slots);
            let material = shared.material(
                authored.color,
                authored.alpha,
                textures,
                deferred,
                materials,
            );
            let Handle::Strong(strong) = &material else {
                unreachable!("placement material has a strong handle")
            };
            shared.watch_lod_material(material.id(), strong, textures);
            MaterialBinding {
                material,
                alpha: authored.alpha,
                textures,
            }
        };
        let stock = binding(0);
        let alternatives = base
            .lod_materials
            .keys()
            .filter_map(|&level| {
                let alternate = binding(level);
                (alternate.material.id() != stock.material.id()).then_some((level, alternate))
            })
            .collect();
        Self {
            base: stock,
            alternatives,
        }
    }

    fn at(&self, level: usize) -> &MaterialBinding {
        self.alternatives
            .binary_search_by_key(&level, |(level, _)| *level)
            .map_or(&self.base, |i| &self.alternatives[i].1)
    }

    pub(super) fn supports_deferred_color(&self) -> bool {
        matches!(
            self.base.alpha,
            BaseAlpha::Opaque {} | BaseAlpha::Mask { .. }
        ) && self.alternatives.iter().all(|(_, binding)| {
            matches!(binding.alpha, BaseAlpha::Opaque {} | BaseAlpha::Mask { .. })
        })
    }

    pub(super) fn material_ids(&self) -> impl Iterator<Item = AssetId<StandardMaterial>> + '_ {
        std::iter::once(self.base.material.id()).chain(
            self.alternatives
                .iter()
                .map(|(_, binding)| binding.material.id()),
        )
    }

    pub(super) fn alternate_textures(
        &self,
        ordinal: usize,
    ) -> impl Iterator<Item = TextureBinding> + '_ {
        self.alternatives.iter().flat_map(move |(_, binding)| {
            binding
                .textures
                .iter()
                .map(move |(role, slot)| TextureBinding {
                    role,
                    slot,
                    ordinal,
                    material: binding.material.id(),
                })
        })
    }
}

pub(super) struct MaterialLodDraw {
    pub(super) profile: Arc<MaterialProfile>,
    pub(super) ordinal: usize,
    pub(super) batch: Option<([Vec3; 2], Vec3, u32)>,
    pub(super) startup_wanted: usize,
    pub(super) active_level: Option<usize>,
}

impl MaterialLodDraw {
    pub(super) fn active_surface(
        &self,
        material: AssetId<StandardMaterial>,
    ) -> Option<(usize, BaseAlpha, MaterialTextures)> {
        let level = self.active_level?;
        let binding = self.profile.at(level);
        (binding.material.id() == material).then_some((level, binding.alpha, binding.textures))
    }

    pub(super) fn update_batch(&mut self, bounds: Aabb, widths: Vec3, count: u32) {
        self.batch = Some((
            [
                (bounds.center - bounds.half_extents).into(),
                (bounds.center + bounds.half_extents).into(),
            ],
            widths,
            count,
        ));
    }

    pub(super) fn footprint(&self, index: &PlacementIndex) -> ([Vec3; 2], Vec3, u32) {
        self.batch.unwrap_or_else(|| {
            let bounds = index.subject(self.ordinal).bounds.world_bounds();
            (bounds, bounds[1] - bounds[0], 1)
        })
    }

    pub(super) fn select<'a>(
        &self,
        wanted: usize,
        tiers: &'a [(Tier, Handle<Mesh>)],
        prepared_materials: &HashSet<AssetId<StandardMaterial>>,
    ) -> Option<(Tier, &'a Handle<Mesh>, &Handle<StandardMaterial>)> {
        let finer = tiers.partition_point(|(tier, _)| tier.level <= wanted);
        tiers[..finer]
            .iter()
            .rev()
            .chain(&tiers[finer..])
            .find_map(|(tier, mesh)| {
                let binding = self.profile.at(tier.level);
                prepared_materials
                    .contains(&binding.material.id())
                    .then_some((*tier, mesh, &binding.material))
            })
    }
}

pub(super) fn install(
    draw: &mut DrawAsset,
    mesh: &Handle<Mesh>,
    material: &Handle<StandardMaterial>,
    commands: &mut Commands,
) -> bool {
    let (entity, current_mesh, current_material) = draw;
    let mesh_changed = *current_mesh != Some(mesh.id());
    let material_changed = *current_material != material.id();
    if !mesh_changed && !material_changed {
        return false;
    }
    let mut draw = commands.entity(*entity);
    if material_changed {
        // Extraction sees both bindings together and can requeue into the new phase.
        draw.insert((Mesh3d(mesh.clone()), MeshMaterial3d(material.clone())));
    } else {
        // A geometry-only transition must not dirty material or shadow bindings.
        draw.insert(Mesh3d(mesh.clone()));
    }
    *current_mesh = Some(mesh.id());
    *current_material = material.id();
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::ecs::world::CommandQueue;
    use mundus_vfs::Vfs;
    use mundus_world::{BaseAlpha, LodMaterial, WorldIndex};

    #[test]
    fn distance_band_waits_for_prepared_material_and_switches_both_bindings() {
        let index = Arc::new(
            WorldIndex::from_bytes(include_bytes!(
                "../../../../data/portal-lab/world/portal-lab/index.json"
            ))
            .unwrap(),
        );
        let index = crate::test_content::portal_world(index);
        let mut meshes = crate::geometry::MeshStream::new(
            Arc::new(Vfs::new(Vec::new())),
            index.clone(),
            default(),
            default(),
            None,
        )
        .unwrap();
        let index = crate::SceneIndex::new(index);
        let slot = index.2.meshes["sculpture"];
        let mut base = index.0.render_bases()[index.2.bases["sculpture"]].clone();
        base.alpha = BaseAlpha::Mask { cutoff: 0.4 };
        base.base_color_texture = None;
        base.lod_materials.insert(
            2,
            LodMaterial {
                color: [0.3, 0.6, 0.1],
                alpha: BaseAlpha::Opaque {},
                base_color_texture: None,
                normal_texture: None,
                metallic_roughness_texture: None,
            },
        );
        let mut material_assets = Assets::<StandardMaterial>::default();
        let profile = Arc::new(MaterialProfile::new(
            &base,
            false,
            &index.2,
            &mut PlacementAssets::default(),
            &mut material_assets,
        ));
        let representation = MaterialLodDraw {
            profile,
            ordinal: 0,
            batch: None,
            startup_wanted: 0,
            active_level: None,
        };
        let mut mesh_assets = Assets::default();
        meshes.publish_test_lod(&mut mesh_assets, slot, 0);
        meshes.publish_test_lod(&mut mesh_assets, slot, 2);
        let tiers = meshes.representation_tiers(slot);
        let detail = representation.profile.at(0).material.id();
        let crown = representation.profile.at(2).material.id();
        let mut prepared = HashSet::from([detail]);
        let (tier, mesh, material) = representation.select(2, &tiers, &prepared).unwrap();
        assert_eq!(tier.level, 0);
        assert_eq!(material.id(), detail);
        assert!(matches!(
            material_assets.get(detail).unwrap().alpha_mode,
            AlphaMode::Mask(0.4)
        ));

        let mut world = World::new();
        let entity = world.spawn(MeshMaterial3d(material.clone())).id();
        let mut draw = (entity, None, detail);
        let mut queue = CommandQueue::default();
        world.clear_trackers();
        assert!(install(
            &mut draw,
            mesh,
            material,
            &mut Commands::new(&mut queue, &world)
        ));
        queue.apply(&mut world);
        assert_eq!(world.get::<Mesh3d>(entity).unwrap().id(), mesh.id());
        assert_eq!(
            world
                .query_filtered::<Entity, Changed<MeshMaterial3d<StandardMaterial>>>()
                .iter(&world)
                .count(),
            0,
            "publishing geometry with the same material leaves its change tick alone"
        );
        assert_eq!(
            world
                .get::<MeshMaterial3d<StandardMaterial>>(entity)
                .unwrap()
                .id(),
            detail
        );

        prepared.insert(crown);
        let (tier, mesh, material) = representation.select(2, &tiers, &prepared).unwrap();
        assert_eq!(tier.level, 2);
        assert_eq!(material.id(), crown);
        assert!(matches!(
            material_assets.get(crown).unwrap().alpha_mode,
            AlphaMode::Opaque
        ));
        assert!(install(
            &mut draw,
            mesh,
            material,
            &mut Commands::new(&mut queue, &world)
        ));
        queue.apply(&mut world);
        assert_eq!(world.get::<Mesh3d>(entity).unwrap().id(), mesh.id());
        assert_eq!(
            world
                .get::<MeshMaterial3d<StandardMaterial>>(entity)
                .unwrap()
                .id(),
            crown
        );
    }
}
