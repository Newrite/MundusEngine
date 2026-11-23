//! Live validity of the entire immutable packed writer domain.

use super::{AuthoredAssets, Early, SourceInputs};
use crate::{
    geometry::MeshStream, render::shadow_lod::tile_payload::CasterAlpha, stream::Stream,
    texture::TextureStream,
};
use bevy::{
    camera::{
        primitives::Aabb,
        visibility::{NoAutoAabb, RenderLayers, VisibilityRange},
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
    pub(super) draw: usize,
    pub(super) parent: Entity,
    pub(super) material: AssetId<StandardMaterial>,
    pub(super) slot: usize,
    pub(super) render: Entity,
    pub(super) pose: Affine3A,
    pub(super) instances: Option<Weak<[Affine3A]>>,
    pub(super) group_bounds: Option<Aabb>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ProofFailure {
    Pending(&'static str),
    Changed(&'static str),
}

impl Writer {
    pub(super) fn validate(
        &self,
        entity: EntityRef,
        layers: &RenderLayers,
        assigned_mesh: Option<AssetId<Mesh>>,
        may_still_use_mesh: impl FnOnce(AssetId<Mesh>) -> bool,
    ) -> Result<(), ProofFailure> {
        use ProofFailure::{Changed, Pending};
        if entity
            .get::<ChildOf>()
            .is_none_or(|parent| parent.parent() != self.parent)
            || entity.get::<RenderLayers>() != Some(layers)
        {
            return Err(Changed(
                "writer parent or render layers differ from packed owner",
            ));
        }
        if entity.get::<Visibility>() == Some(&Visibility::Hidden)
            || entity.contains::<NotShadowCaster>()
            || entity.contains::<SkinnedMesh>()
            || entity.contains::<MeshMorphWeights>()
            || entity.contains::<VisibilityRange>()
        {
            return Err(Changed(
                "writer visibility or caster representation differs from authored data",
            ));
        }
        if entity
            .get::<Transform>()
            .is_none_or(|transform| transform.compute_affine() != self.pose)
        {
            return Err(Changed("writer local pose differs from authored data"));
        }
        if !match (&self.instances, entity.get::<StaticMeshInstances>()) {
            (None, None) => true,
            (Some(expected), Some(instances)) => expected.ptr_eq(&instances.pose_lifetime()),
            _ => false,
        } {
            return Err(Changed("writer ordered pose owner changed"));
        }
        // Bevy recomputes singleton Aabbs from the selected stock Mesh3d tier.
        // Only a group's stream-owned aggregate bounds are part of its certificate.
        if let Some(bounds) = &self.group_bounds {
            if !entity.contains::<NoAutoAabb>() {
                return Err(Changed("writer group allows automatic bounds replacement"));
            }
            if entity.get::<Aabb>() != Some(bounds) {
                return Err(Changed("writer group lost its authored aggregate bounds"));
            }
        }
        let material = entity
            .get::<MeshMaterial3d<StandardMaterial>>()
            .ok_or(Pending("writer material component is pending"))?;
        if material.id() != self.material {
            return Err(Changed("writer material handle differs from packed owner"));
        }
        if phase_render_entity(entity) != self.render {
            return Err(Pending("writer render identity was replaced"));
        }
        if !visible(entity)
            || entity
                .get::<GlobalTransform>()
                .is_none_or(|transform| transform.affine() != self.pose)
        {
            return Err(Pending(
                "writer inherited visibility or global pose is pending",
            ));
        }
        let mesh = entity
            .get::<Mesh3d>()
            .ok_or(Pending("writer Mesh3d is pending"))?
            .id();
        let assigned = assigned_mesh.ok_or(Pending("stream-owned mesh assignment is pending"))?;
        if mesh != assigned {
            return Err(if may_still_use_mesh(mesh) {
                Pending("writer is waiting for its current stream-owned mesh")
            } else {
                Changed("writer mesh handle is foreign to its packed owner")
            });
        }
        Ok(())
    }
}

/// Match directional Mesh3d visibility extraction, which keys unsynchronized
/// rigid meshes by MainEntity with a placeholder render entity.
pub(super) fn phase_render_entity(entity: EntityRef) -> Entity {
    entity
        .get::<RenderEntity>()
        .map_or(Entity::PLACEHOLDER, RenderEntity::id)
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

pub(super) fn validate_material(
    recipe: CasterAlpha,
    material: Option<&StandardMaterial>,
    current_image: impl FnOnce(usize) -> Option<AssetId<Image>>,
    image_may_be_pending: impl FnOnce(usize, AssetId<Image>) -> bool,
) -> Result<(), ProofFailure> {
    use ProofFailure::{Changed, Pending};
    let material = material.ok_or(Pending("writer material asset is pending"))?;
    let (alpha, texture) = match recipe {
        CasterAlpha::Opaque => (BaseAlpha::Opaque {}, None),
        CasterAlpha::Mask { cutoff, texture } => (
            BaseAlpha::Mask {
                cutoff: f32::from_bits(cutoff),
            },
            texture,
        ),
    };
    if !crate::rtgi::raster_caster(alpha, material)
        || material.base_color.to_linear().alpha.to_bits() != 1_f32.to_bits()
        || material.uv_transform != Affine2::IDENTITY
        || material.base_color_channel != UvChannel::Uv0
    {
        return Err(Changed(
            "writer material shader properties differ from its authored recipe",
        ));
    }
    if recipe == CasterAlpha::Opaque {
        return Ok(());
    }
    let actual = material.base_color_texture.as_ref().map(Handle::id);
    if let Some(slot) = texture {
        let image = actual
            .filter(|id| *id != AssetId::default())
            .ok_or(Pending("writer authored alpha uses a placeholder texture"))?;
        if current_image(slot) != Some(image) {
            return Err(if image_may_be_pending(slot, image) {
                Pending("writer authored alpha residency is pending")
            } else {
                Changed("writer alpha image is foreign to its packed texture slot")
            });
        }
    } else if actual.is_some() {
        return Err(Changed("writer has no authored alpha texture"));
    }
    Ok(())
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
    Or<(Changed<Aabb>, Changed<NoAutoAabb>, Added<VisibilityRange>)>,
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
    aggregate_bounds: RemovedComponents<'w, 's, NoAutoAabb>,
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
            .chain(self.aggregate_bounds.read())
    }
}

pub(super) fn check(
    sources: SourceInputs,
    mut early: ResMut<Early>,
    stream: Extract<Res<Stream>>,
    geometry: Extract<Res<MeshStream>>,
    textures: Extract<Option<Res<TextureStream>>>,
    materials: Extract<Res<Assets<StandardMaterial>>>,
    changed: Extract<Query<Entity, (With<ChildOf>, ChangedWriter)>>,
    entities: Extract<Query<EntityRef>>,
    mut removed: Extract<Removed>,
    mut material_events: Extract<MessageReader<AssetEvent<StandardMaterial>>>,
) {
    let Some(scene) = sources.writer_source() else {
        return;
    };
    if early.authority.select(scene.placements, scene.room) {
        early.writers = Writers::default();
        early.draft = None;
        early.ready = None;
        early.revision = None;
    }
    if !early.authority.current(scene.placements, scene.room) {
        return;
    }
    let source = scene.placements;
    early.asset_wait = scene
        .assets
        .and_then(|assets| asset_wait(assets, &geometry, textures.as_deref()));
    let retained_page =
        |page, root| stream.packed_shadow_page_root(source, scene.room, page) == Some(root);
    let registries =
        std::iter::once(&early.writers).chain(early.draft.iter().map(|draft| &draft.writers));
    let current_image = |slot| {
        textures
            .as_ref()?
            .confirmed_tail(slot)
            .map(|(image, _, _)| image)
    };
    let transitioning_image = |slot, id| {
        textures
            .as_ref()
            .is_some_and(|textures| textures.active_images(slot).contains(&Some(id)))
    };
    let mut pending = None;
    let material_modified = material_events.read().find_map(|event| {
        let (AssetEvent::Modified { id } | AssetEvent::Removed { id }) = *event else {
            return None;
        };
        registries.clone().find_map(|writers| {
            let &recipe = writers.materials.get(&id)?;
            let result = validate_material(
                recipe,
                materials.get(id),
                current_image,
                transitioning_image,
            );
            let Err(failure) = result else { return None };
            let live = writers
                .draws
                .values()
                .any(|writer| writer.material == id && retained_page(writer.page, writer.parent));
            if !live {
                return None;
            }
            match failure {
                ProofFailure::Pending(reason) => {
                    pending = Some(reason);
                    None
                }
                ProofFailure::Changed(reason) => Some(reason),
            }
        })
    });
    let check_entity = |id| {
        use ProofFailure::{Changed, Pending};
        let mut by_registry =
            std::iter::once(&early.writers).chain(early.draft.iter().map(|draft| &draft.writers));
        by_registry.find_map(|writers| {
            if let Some(&page) = writers.pages.get(&id)
                && retained_page(page, id)
            {
                return (!entities
                    .get(id)
                    .is_ok_and(|root| root_current(root, Some(scene.room))))
                .then_some(Changed("authored page root moved or was hidden"));
            }
            let writer = writers.draws.get(&id)?;
            if !retained_page(writer.page, writer.parent) {
                return None;
            }
            let Ok(entity) = entities.get(id) else {
                return Some(Changed("live stream-owned writer was removed"));
            };
            let Some((mesh, material)) = stream.packed_shadow_draw(
                source,
                scene.room,
                writer.page,
                writer.parent,
                writer.draw,
                id,
            ) else {
                return Some(Pending("writer is waiting for its packed draw owner"));
            };
            if material != writer.material {
                return Some(Changed("stream changed authored writer material identity"));
            }
            writer
                .validate(entity, &early.room_layers, mesh, |actual| {
                    authored_mesh(&geometry, writer.slot, actual)
                })
                .err()
        })
    };
    let root_current_now = entities
        .get(scene.room)
        .is_ok_and(|root| root_current(root, None));
    let reason = if !root_current_now {
        Some("authored room root moved or was hidden")
    } else if material_modified.is_some() {
        material_modified
    } else if !early.writers.draws.is_empty() || early.draft.is_some() {
        changed
            .iter()
            .chain(removed.entities())
            .find_map(|id| match check_entity(id)? {
                ProofFailure::Pending(reason) => {
                    pending = Some(reason);
                    None
                }
                ProofFailure::Changed(reason) => Some(reason),
            })
    } else {
        None
    };
    if let Some(reason) = reason {
        early.authority.revoke(reason);
        early.ready = None;
        early.draft = None;
    } else if let Some(reason) = early.asset_wait.or(pending) {
        early.ready = None;
        early.revision = None;
        early.draft = None;
        early.member_wait = Some(reason);
    }
}

// Inspect the arena's logical asset variants, including ones whose writer pages
// are dormant. The leases already carry their trust across scene selection.
fn asset_wait(
    assets: AuthoredAssets<'_>,
    geometry: &MeshStream,
    textures: Option<&TextureStream>,
) -> Option<&'static str> {
    let tainted_mesh = |slot| geometry.shadow_mesh_bytes_tainted(slot);
    let tainted_alpha =
        |slot| textures.is_some_and(|stream| stream.shadow_tail_bytes_tainted(slot));
    let (mesh, alpha) = match assets {
        AuthoredAssets::Live(arena) => (
            arena
                .meshes
                .keys()
                .any(|variant| tainted_mesh(variant.slot)),
            arena.alpha.keys().copied().any(tainted_alpha),
        ),
        AuthoredAssets::Restored(caster) => (
            caster.mesh_slots.iter().copied().any(tainted_mesh),
            caster.alpha_slots.iter().copied().any(tainted_alpha),
        ),
    };
    if mesh {
        return Some("current packed caster mesh bytes changed");
    }
    if alpha {
        return Some("current packed caster alpha bytes changed");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_mesh_without_subentity_uses_the_stock_phase_placeholder() {
        let mut world = World::new();
        let render = world.spawn_empty().id();
        let main = world.spawn(Mesh3d(Handle::default())).id();
        assert_eq!(phase_render_entity(world.entity(main)), Entity::PLACEHOLDER);
        world.entity_mut(main).insert(RenderEntity::from(render));
        assert_eq!(phase_render_entity(world.entity(main)), render);
    }

    #[test]
    fn packed_writer_allows_automatic_singleton_bounds_but_guards_authored_state() {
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
        let mut registered = Writer {
            draw: 0,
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
            group_bounds: None,
        };
        let matches = |world: &World| {
            registered
                .validate(world.entity(draw), &layers, Some(mesh.id()), |_| false)
                .is_ok()
        };
        assert!(matches(&world));
        assert_eq!(
            registered.validate(world.entity(draw), &layers, None, |_| false),
            Err(ProofFailure::Pending(
                "stream-owned mesh assignment is pending"
            )),
        );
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

        world.entity_mut(draw).remove::<NotShadowCaster>();
        let union = Aabb::from_min_max(Vec3::splat(-2.0), Vec3::splat(2.0));
        let coarse = Aabb::from_min_max(Vec3::splat(-1.0), Vec3::splat(1.0));
        world.entity_mut(draw).insert(union);
        assert!(matches(&world));
        world.entity_mut(draw).insert(coarse);
        assert!(matches(&world));

        let instances = StaticMeshInstances::new(Arc::from([Affine3A::IDENTITY])).unwrap();
        registered.instances = Some(instances.pose_lifetime());
        registered.group_bounds = Some(union);
        world.entity_mut(draw).insert((instances, union));
        assert!(
            registered
                .validate(world.entity(draw), &layers, Some(mesh.id()), |_| false)
                .is_ok()
        );
        world.entity_mut(draw).insert(coarse);
        assert_eq!(
            registered.validate(world.entity(draw), &layers, Some(mesh.id()), |_| false),
            Err(ProofFailure::Changed(
                "writer group lost its authored aggregate bounds"
            )),
        );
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
            validate_material(
                recipe,
                assets.get(material.id()),
                |slot| (slot == 7).then_some(image),
                |_, _| false,
            )
            .is_ok()
        };
        assert!(matches(&materials, tail_a.id()));
        materials.get_mut(material.id()).unwrap().base_color_texture = Some(Handle::default());
        assert_eq!(
            validate_material(recipe, materials.get(material.id()), |_| None, |_, _| false),
            Err(ProofFailure::Pending(
                "writer authored alpha uses a placeholder texture"
            )),
        );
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
