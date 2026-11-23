//! Live validity of the entire immutable packed writer domain.

use super::{Early, Upload};
use crate::{
    geometry::MeshStream, render::shadow_lod::tile_payload::CasterAlpha, stream::Stream,
    texture::TextureStream,
};
use bevy::{
    camera::{
        primitives::Aabb,
        visibility::{NoCpuCulling, NoFrustumCulling, RenderLayers, VisibilityRange},
    },
    ecs::{system::SystemParam, world::EntityRef},
    light::NotShadowCaster,
    math::{Affine2, Affine3A},
    mesh::{UvChannel, morph::MeshMorphWeights, skinning::SkinnedMesh},
    pbr::StaticMeshInstances,
    prelude::*,
    render::{Extract, sync_world::RenderEntity},
};
use mundus_world::{BaseAlpha, PlacementPageId, PlacementPages};
use std::{
    collections::BTreeMap,
    sync::{Arc, Weak},
};

#[derive(Default)]
pub(super) struct Authority {
    source: Option<Arc<PlacementPages>>,
    room: Option<Entity>,
    revoked: Option<&'static str>,
}

impl Authority {
    pub(super) fn select(&mut self, source: &Arc<PlacementPages>, room: Entity) -> bool {
        if self.room == Some(room)
            && self
                .source
                .as_ref()
                .is_some_and(|old| Arc::ptr_eq(old, source))
        {
            return false;
        }
        *self = Self {
            source: Some(source.clone()),
            room: Some(room),
            revoked: None,
        };
        true
    }

    pub(super) fn revoke(&mut self, reason: &'static str) {
        if self.revoked.is_none() {
            self.revoked = Some(reason);
            warn!(reason, "whole authored C3 source revoked before queues");
        }
    }

    pub(super) fn current(&self, source: &Arc<PlacementPages>, room: Entity) -> bool {
        self.revoked.is_none()
            && self.room == Some(room)
            && self
                .source
                .as_ref()
                .is_some_and(|old| Arc::ptr_eq(old, source))
    }
}

#[derive(Default)]
pub(super) struct Writers {
    pub(super) draws: BTreeMap<Entity, Writer>,
    pub(super) materials: BTreeMap<AssetId<StandardMaterial>, CasterAlpha>,
    pub(super) pages: BTreeMap<Entity, PlacementPageId>,
}

pub(super) struct Writer {
    pub(super) page: PlacementPageId,
    pub(super) parent: Entity,
    pub(super) material: AssetId<StandardMaterial>,
    pub(super) slot: usize,
    pub(super) render: Entity,
    pub(super) pose: Affine3A,
    pub(super) instances: Option<Weak<[Affine3A]>>,
    pub(super) bounds: Option<Aabb>,
    pub(super) no_cpu_culling: bool,
    pub(super) no_frustum_culling: bool,
}

impl Writer {
    pub(super) fn matches(
        &self,
        entity: EntityRef,
        layers: &RenderLayers,
        mesh_allowed: impl FnOnce(AssetId<Mesh>) -> bool,
    ) -> bool {
        entity
            .get::<RenderEntity>()
            .is_some_and(|render| render.id() == self.render)
            && entity
                .get::<ChildOf>()
                .is_some_and(|parent| parent.parent() == self.parent)
            && entity
                .get::<MeshMaterial3d<StandardMaterial>>()
                .is_some_and(|material| material.id() == self.material)
            && entity
                .get::<Mesh3d>()
                .is_some_and(|mesh| mesh_allowed(mesh.id()))
            && entity.get::<RenderLayers>() == Some(layers)
            && visible(entity)
            && entity
                .get::<Transform>()
                .is_some_and(|transform| transform.compute_affine() == self.pose)
            && entity
                .get::<GlobalTransform>()
                .is_some_and(|transform| transform.affine() == self.pose)
            && !entity.contains::<NotShadowCaster>()
            && !entity.contains::<SkinnedMesh>()
            && !entity.contains::<MeshMorphWeights>()
            && !entity.contains::<VisibilityRange>()
            && entity.get::<Aabb>() == self.bounds.as_ref()
            && entity.contains::<NoCpuCulling>() == self.no_cpu_culling
            && entity.contains::<NoFrustumCulling>() == self.no_frustum_culling
            && match (&self.instances, entity.get::<StaticMeshInstances>()) {
                (None, None) => true,
                (Some(expected), Some(instances)) => expected.ptr_eq(&instances.pose_lifetime()),
                _ => false,
            }
    }
}

pub(super) fn visible(entity: EntityRef) -> bool {
    entity
        .get::<InheritedVisibility>()
        .is_some_and(|visibility| visibility.get())
        && entity
            .get::<Visibility>()
            .is_some_and(|visibility| *visibility != Visibility::Hidden)
}

pub(super) fn root_current(root: EntityRef, parent: Option<Entity>) -> bool {
    visible(root)
        && root.get::<Transform>() == Some(&Transform::IDENTITY)
        && root.get::<GlobalTransform>() == Some(&GlobalTransform::IDENTITY)
        && parent.is_none_or(|parent| {
            root.get::<ChildOf>()
                .is_some_and(|child| child.parent() == parent)
        })
}

pub(super) fn authored_material(
    recipe: CasterAlpha,
    material: &StandardMaterial,
    current_image: impl FnOnce(usize) -> Option<AssetId<Image>>,
) -> bool {
    let (alpha, texture) = match recipe {
        CasterAlpha::Opaque => (BaseAlpha::Opaque {}, None),
        CasterAlpha::Mask { cutoff, texture } => (
            BaseAlpha::Mask {
                cutoff: f32::from_bits(cutoff),
            },
            texture,
        ),
    };
    crate::rtgi::raster_caster(alpha, material)
        && material.base_color.to_linear().alpha.to_bits() == 1_f32.to_bits()
        && material.uv_transform == Affine2::IDENTITY
        && material.base_color_channel == UvChannel::Uv0
        && match recipe {
            CasterAlpha::Opaque => true,
            _ => {
                material.base_color_texture.as_ref().map(Handle::id)
                    == texture.map(|slot| current_image(slot).unwrap_or_default())
            }
        }
}

pub(super) fn authored_mesh(geometry: &MeshStream, slot: usize, id: AssetId<Mesh>) -> bool {
    geometry
        .spatial_lods(slot)
        .handles()
        .into_iter()
        .flatten()
        .any(|mesh| mesh == id)
}

type ChangedWriter = Or<(
    Changed<ChildOf>,
    Changed<Mesh3d>,
    Changed<MeshMaterial3d<StandardMaterial>>,
    Changed<Transform>,
    Changed<GlobalTransform>,
    Changed<RenderLayers>,
    Changed<Visibility>,
    Changed<InheritedVisibility>,
    Changed<StaticMeshInstances>,
    Changed<RenderEntity>,
    Added<NotShadowCaster>,
    Added<SkinnedMesh>,
    Added<MeshMorphWeights>,
    Or<(
        Changed<Aabb>,
        Added<VisibilityRange>,
        Added<NoCpuCulling>,
        Added<NoFrustumCulling>,
    )>,
)>;

#[derive(SystemParam)]
pub(super) struct Removed<'w, 's> {
    parent: RemovedComponents<'w, 's, ChildOf>,
    mesh: RemovedComponents<'w, 's, Mesh3d>,
    material: RemovedComponents<'w, 's, MeshMaterial3d<StandardMaterial>>,
    transform: RemovedComponents<'w, 's, Transform>,
    global: RemovedComponents<'w, 's, GlobalTransform>,
    layers: RemovedComponents<'w, 's, RenderLayers>,
    visibility: RemovedComponents<'w, 's, Visibility>,
    inherited: RemovedComponents<'w, 's, InheritedVisibility>,
    instances: RemovedComponents<'w, 's, StaticMeshInstances>,
    render: RemovedComponents<'w, 's, RenderEntity>,
    bounds: RemovedComponents<'w, 's, Aabb>,
    no_cpu: RemovedComponents<'w, 's, NoCpuCulling>,
    no_frustum: RemovedComponents<'w, 's, NoFrustumCulling>,
}

impl Removed<'_, '_> {
    fn entities(&mut self) -> impl Iterator<Item = Entity> + '_ {
        self.parent
            .read()
            .chain(self.mesh.read())
            .chain(self.material.read())
            .chain(self.transform.read())
            .chain(self.global.read())
            .chain(self.layers.read())
            .chain(self.visibility.read())
            .chain(self.inherited.read())
            .chain(self.instances.read())
            .chain(self.render.read())
            .chain(self.bounds.read())
            .chain(self.no_cpu.read())
            .chain(self.no_frustum.read())
    }
}

pub(super) fn check(
    upload: Res<Upload>,
    mut early: ResMut<Early>,
    stream: Extract<Res<Stream>>,
    geometry: Extract<Res<MeshStream>>,
    textures: Extract<Option<Res<TextureStream>>>,
    materials: Extract<Res<Assets<StandardMaterial>>>,
    changed: Extract<Query<Entity, (With<ChildOf>, ChangedWriter)>>,
    entities: Extract<Query<EntityRef>>,
    mut removed: Extract<Removed>,
    mut mesh_events: Extract<MessageReader<AssetEvent<Mesh>>>,
    mut material_events: Extract<MessageReader<AssetEvent<StandardMaterial>>>,
    mut image_events: Extract<MessageReader<AssetEvent<Image>>>,
) {
    let Some(scene) = &upload.wanted else { return };
    if early.authority.select(&scene.placements, scene.room) {
        early.writers = Writers::default();
        early.draft = None;
        early.ready = None;
        early.revision = None;
    }
    if !early.authority.current(&scene.placements, scene.room) {
        return;
    }
    let source = &scene.placements;
    let retained_page =
        |page, root| stream.packed_shadow_page_root(source, scene.room, page) == Some(root);
    let registries =
        std::iter::once(&early.writers).chain(early.draft.iter().map(|draft| &draft.writers));
    let mesh_modified = mesh_events.read().any(|event| {
        let (AssetEvent::Modified { id } | AssetEvent::Removed { id }) = *event else {
            return false;
        };
        geometry.shadow_capture_tiers().any(|(mesh, slot, _, _)| {
            mesh == id
                && upload
                    .resident
                    .as_ref()
                    .is_none_or(|arena| arena.meshes.keys().any(|variant| variant.slot == slot))
        })
    });
    let image_modified = image_events.read().any(|event| {
        let (AssetEvent::Modified { id } | AssetEvent::Removed { id }) = *event else {
            return false;
        };
        textures.as_ref().is_some_and(|textures| {
            textures.shadow_tails().any(|(_, tail)| {
                tail.image == id
                    && upload
                        .resident
                        .as_ref()
                        .is_none_or(|arena| arena.alpha_texture(tail.slot).is_some())
            })
        })
    });
    let material_modified = material_events.read().any(|event| {
        let (AssetEvent::Modified { id } | AssetEvent::Removed { id }) = *event else {
            return false;
        };
        registries.clone().any(|writers| {
            let Some(&recipe) = writers.materials.get(&id) else {
                return false;
            };
            let incompatible = materials.get(id).is_none_or(|material| {
                !authored_material(recipe, material, |slot| {
                    textures
                        .as_ref()?
                        .confirmed_tail(slot)
                        .map(|(image, _, _)| image)
                })
            });
            // A shared asset may disappear after the last ordinary streamer
            // eviction. Only an incompatible asset still used by an authored
            // writer can invalidate the atlas for this source epoch.
            incompatible
                && writers.draws.values().any(|writer| {
                    writer.material == id && retained_page(writer.page, writer.parent)
                })
        })
    });
    let check_entity = |id| {
        if id == scene.room {
            return !entities.get(id).is_ok_and(|root| root_current(root, None));
        }
        let mut registries =
            std::iter::once(&early.writers).chain(early.draft.iter().map(|draft| &draft.writers));
        registries.any(|writers| {
            if let Some(&page) = writers.pages.get(&id)
                && retained_page(page, id)
            {
                return !entities
                    .get(id)
                    .is_ok_and(|root| root_current(root, Some(scene.room)));
            }
            if let Some(writer) = writers.draws.get(&id)
                && retained_page(writer.page, writer.parent)
            {
                return !entities.get(id).is_ok_and(|entity| {
                    writer.matches(entity, &early.room_layers, |mesh| {
                        authored_mesh(&geometry, writer.slot, mesh)
                    })
                });
            }
            false
        })
    };
    let root_current_now = entities
        .get(scene.room)
        .is_ok_and(|root| root_current(root, None));
    let reason = if !root_current_now {
        Some("authored room root moved or was hidden")
    } else if mesh_modified {
        Some("in-place authored caster mesh change")
    } else if image_modified {
        Some("in-place authored alpha image change")
    } else if material_modified {
        Some("current material differs from the authored shadow recipe")
    } else if (!early.writers.draws.is_empty() || early.draft.is_some())
        && changed.iter().chain(removed.entities()).any(check_entity)
    {
        Some("live authored caster or its root changed outside stream ownership")
    } else {
        None
    };
    if let Some(reason) = reason {
        early.authority.revoke(reason);
        early.ready = None;
        early.draft = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_registered_writer_cannot_contribute_after_moving_or_hiding() {
        let mut world = World::new();
        let root = world.spawn_empty().id();
        let render = world.spawn_empty().id();
        let mesh: Handle<Mesh> = Handle::default();
        let material: Handle<StandardMaterial> = Handle::default();
        let layers = RenderLayers::layer(1);
        let draw = world
            .spawn((
                ChildOf(root),
                Mesh3d(mesh.clone()),
                MeshMaterial3d(material.clone()),
                Transform::IDENTITY,
                GlobalTransform::IDENTITY,
                Visibility::Inherited,
                InheritedVisibility::VISIBLE,
                layers.clone(),
                RenderEntity::from(render),
            ))
            .id();
        let registered = Writer {
            page: PlacementPageId {
                cell: [1, 2],
                shard: 0,
            },
            parent: root,
            material: material.id(),
            slot: 0,
            render,
            pose: Affine3A::IDENTITY,
            instances: None,
            bounds: None,
            no_cpu_culling: false,
            no_frustum_culling: false,
        };
        let matches =
            |world: &World| registered.matches(world.entity(draw), &layers, |id| id == mesh.id());
        assert!(matches(&world));
        world
            .entity_mut(draw)
            .insert(Transform::from_xyz(1., 0., 0.));
        assert!(!matches(&world));
        world
            .entity_mut(draw)
            .insert((Transform::IDENTITY, Visibility::Hidden));
        assert!(!matches(&world));
        world
            .entity_mut(draw)
            .insert((Visibility::Inherited, NotShadowCaster));
        assert!(!matches(&world));
    }

    #[test]
    fn same_material_id_may_rebind_a_cooked_tail_but_cannot_change_cutoff() {
        let mut materials = Assets::<StandardMaterial>::default();
        let mut images = Assets::<Image>::default();
        let tail_a = images.add(Image::default());
        let tail_b = images.add(Image::default());
        let material = materials.add(StandardMaterial {
            alpha_mode: AlphaMode::Mask(0.45),
            base_color_texture: Some(tail_a.clone()),
            ..default()
        });
        let recipe = CasterAlpha::Mask {
            cutoff: 0.45_f32.to_bits(),
            texture: Some(7),
        };
        let matches = |assets: &Assets<StandardMaterial>, image| {
            authored_material(recipe, assets.get(material.id()).unwrap(), |slot| {
                (slot == 7).then_some(image)
            })
        };
        assert!(matches(&materials, tail_a.id()));
        materials.get_mut(material.id()).unwrap().base_color_texture = Some(tail_b.clone());
        assert!(matches(&materials, tail_b.id()));
        materials.get_mut(material.id()).unwrap().alpha_mode = AlphaMode::Mask(0.6);
        assert!(!matches(&materials, tail_b.id()));
    }

    #[test]
    fn source_revoke_is_sticky_through_following_ownership_loss() {
        let mut authority = Authority::default();
        authority.revoke("moved");
        authority.revoke("current page no longer resident");
        assert_eq!(authority.revoked, Some("moved"));
    }
}
