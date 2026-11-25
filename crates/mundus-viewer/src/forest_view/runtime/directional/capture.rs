//! The source roster and model allocations own the immutable row proof. Mutable
//! ECS eligibility and physical material/texture bindings are live at extraction.
use std::sync::{Mutex, Weak};

use super::*;
use bevy::pbr::ForestDirectionalModel;
use mundus_world::hlod::HlodRequest;

pub(super) type Storage<'w, 's> =
    Query<'w, 's, (&'static StaticMeshInstances, &'static GlobalTransform), With<NotShadowCaster>>;

pub(super) struct Live<'a, 'w, 's> {
    pub stream: &'a Stream,
    pub request: HlodRequest,
    pub stock: &'a Stock<'w, 's>,
    pub storage: &'a Storage<'w, 's>,
    pub geometry: &'a MeshStream,
    pub textures: &'a TextureStream,
    pub materials: &'a Assets<StandardMaterial>,
}

#[derive(Default)]
pub(super) struct Capture(Mutex<Option<Certified>>);

struct Certified {
    group: Arc<ForestDirectionalGroup>,
    pages: Vec<(Entity, u64)>,
    mesh_slots: Vec<usize>,
}

impl Capture {
    pub(super) fn resolve(
        &self,
        group: &Group,
        part: &MaterialGroup,
        live: &Live,
    ) -> Option<(Arc<ForestDirectionalGroup>, bool)> {
        let mut cached = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(proof) = cached.as_ref()
            && proof.current(group, part, live)
        {
            return Some((proof.group.clone(), true));
        }
        *cached = certify(group, part, live);
        cached.as_ref().map(|proof| (proof.group.clone(), false))
    }
}

impl Certified {
    fn current(&self, group: &Group, part: &MaterialGroup, live: &Live) -> bool {
        let mut pages = self.pages.iter();
        group
            .source
            .visit_binding_revisions(live.stream, live.request, |root, rev| {
                pages.next() == Some(&(root, rev))
            })
            && pages.next().is_none()
            && self
                .mesh_slots
                .iter()
                .all(|&slot| !live.geometry.shadow_mesh_bytes_tainted(slot))
            && self.group.sources().iter().all(|member| {
                member.poses.as_ref().is_some_and(|poses| {
                    stock_render(live.stock, member.main.id(), poses, member.source)
                        == Some(member.render)
                })
            })
            && part
                .models
                .iter()
                .zip(self.group.models())
                .all(|(owner, expected)| {
                    model_binding(owner, live).is_some_and(|actual| actual.alpha == expected.alpha)
                })
    }
}

fn stock_render(
    stock: &Stock,
    entity: Entity,
    poses: &Weak<[Affine3A]>,
    source: OpaqueShadowSource,
) -> Option<Entity> {
    let (render, rows, pose, visible, mesh, material) = stock.get(entity).ok()?;
    (visible.get()
        && pose.affine() == Affine3A::IDENTITY
        && poses.ptr_eq(&rows.pose_lifetime())
        && mesh.id() == source.mesh
        && material.id() == source.material)
        .then(|| render.id())
}

fn model_binding(model: &ModelAllocation, live: &Live) -> Option<ForestDirectionalModel> {
    let (rows, pose) = live.storage.get(model.storage()).ok()?;
    if pose.affine() != Affine3A::IDENTITY {
        return None;
    }
    let image = model.confirmed_image(live.geometry, live.textures, live.materials)?;
    model.directional_model(rows, image)
}

fn certify(group: &Group, part: &MaterialGroup, live: &Live) -> Option<Certified> {
    let mut pages = Vec::new();
    if !group
        .source
        .visit_binding_revisions(live.stream, live.request, |root, rev| {
            pages.push((root, rev));
            true
        })
    {
        return None;
    }
    let mut mesh_slots = Vec::new();
    let sources = group
        .source
        .source_inputs_where(live.stream, live.request, |material| {
            part.material == material
        })?
        .into_iter()
        .map(|draw| {
            let poses = draw.poses?;
            mesh_slots.push(draw.mesh_slot?);
            let source = OpaqueShadowSource {
                mesh: draw.mesh?,
                material: draw.material,
                members: draw.instances,
            };
            Some(ForestShadowMember {
                main: draw.entity.into(),
                render: stock_render(live.stock, draw.entity, &poses, source)?,
                source,
                poses: Some(poses),
            })
        })
        .collect::<Option<Box<[_]>>>()?;
    mesh_slots.sort_unstable();
    mesh_slots.dedup();
    if mesh_slots
        .iter()
        .any(|&slot| live.geometry.shadow_mesh_bytes_tainted(slot))
    {
        return None;
    }
    let models = part
        .models
        .iter()
        .map(|model| model_binding(model, live))
        .collect::<Option<Box<[_]>>>()?;
    Some(Certified {
        group: Arc::new(ForestDirectionalGroup::new(sources, &part.stock, models)?),
        pages,
        mesh_slots,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::ecs::system::SystemState;

    #[test]
    fn retained_stock_binding_rechecks_raster_eligibility_and_exact_poses() {
        let mut world = World::new();
        let render = world.spawn_empty().id();
        let mesh = Mesh3d::default();
        let material = MeshMaterial3d::<StandardMaterial>::default();
        let rows = || StaticMeshInstances::new(Arc::from([Affine3A::IDENTITY])).unwrap();
        let original = rows();
        let poses = original.pose_lifetime();
        let source = OpaqueShadowSource {
            mesh: mesh.id(),
            material: material.id(),
            members: 1,
        };
        let main = world
            .spawn((
                RenderEntity::from(render),
                mesh,
                material,
                original,
                GlobalTransform::IDENTITY,
                InheritedVisibility::VISIBLE,
            ))
            .id();
        let mut state = SystemState::<Stock>::new(&mut world);
        let mut check =
            |world: &mut World| stock_render(&state.get(world).unwrap(), main, &poses, source);
        assert_eq!(check(&mut world), Some(render));
        world.entity_mut(main).insert(NotShadowCaster);
        assert!(check(&mut world).is_none());
        world
            .entity_mut(main)
            .remove::<NotShadowCaster>()
            .insert(InheritedVisibility::HIDDEN);
        assert!(check(&mut world).is_none());
        world.entity_mut(main).insert(InheritedVisibility::VISIBLE);
        assert_eq!(check(&mut world), Some(render));
        world.entity_mut(main).insert(rows());
        assert!(check(&mut world).is_none());
    }
}
