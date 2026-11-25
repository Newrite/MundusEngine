use super::{LocalShadowMap, ShadowCasterCuts, ShadowCasterPage, SpatialPages};
use crate::{DirectionalLight, NotShadowCaster};
use bevy_camera::{
    primitives::{Aabb, Frustum, Sphere},
    visibility::{
        InheritedVisibility, NoCpuCulling, NoFrustumCulling, RenderLayers, SetViewVisibility,
        ViewVisibility, VisibilityRange, VisibleEntityRanges, VisibleMeshEntities,
    },
};
use bevy_ecs::{prelude::*, query::QueryItem, system::SystemParam};
use bevy_mesh::Mesh3d;
use bevy_transform::components::GlobalTransform;
use bevy_utils::Parallel;
#[cfg(test)]
mod tests;

type Caster = (
    Entity,
    &'static InheritedVisibility,
    Option<&'static RenderLayers>,
    Option<&'static Aabb>,
    Option<&'static GlobalTransform>,
    Has<VisibilityRange>,
    Has<NoFrustumCulling>,
);
type Filter = (
    With<Mesh3d>,
    With<ViewVisibility>,
    Without<NotShadowCaster>,
    Without<DirectionalLight>,
    Without<NoCpuCulling>,
);
type Exceptions = Or<(
    Without<ShadowCasterPage>,
    With<NoFrustumCulling>,
    Without<Aabb>,
    Without<GlobalTransform>,
)>;
type Bounded = (
    With<ShadowCasterPage>,
    Without<NoFrustumCulling>,
    With<Aabb>,
    With<GlobalTransform>,
);

/// Work performed once per physical local shadow map during stock mesh visibility.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LocalShadowWork {
    pub stock_visits: usize,
    pub hit_pages: usize,
    pub fallback_pages: usize,
    pub member_visits: usize,
    pub frustum_tests: usize,
}

#[derive(Default)]
struct Visible {
    hits: Vec<(Entity, u8)>,
    work: LocalShadowWork,
}

struct PhysicalLight<'a> {
    frusta: &'a [Frustum],
    sphere: Sphere,
    layers: &'a RenderLayers,
    ranges: Option<&'a VisibleEntityRanges>,
    lod_origin: Option<Entity>,
}

impl PhysicalLight<'_> {
    fn check(&self, item: QueryItem<Caster>, mask: u8, output: &mut Visible) {
        let (entity, inherited, layers, aabb, transform, has_range, no_cull) = item;
        if !inherited.get()
            || !self.layers.intersects(layers.unwrap_or_default())
            || (has_range
                && self.ranges.is_some_and(|ranges| {
                    self.lod_origin
                        .is_none_or(|origin| !ranges.entity_is_in_range_of_view(entity, origin))
                }))
        {
            return;
        }
        let mut hits = mask;
        if let (false, Some(aabb), Some(transform)) = (no_cull, aabb, transform) {
            let world = transform.affine();
            if !self.sphere.intersects_obb(aabb, &world) {
                return;
            }
            for (i, frustum) in self.frusta.iter().enumerate() {
                if mask & (1 << i) != 0 {
                    output.work.frustum_tests += 1;
                    if !frustum.intersects_obb(aabb, &world, true, true) {
                        hits &= !(1 << i);
                    }
                }
            }
        }
        if hits != 0 {
            output.hits.push((entity, hits));
        }
    }
}

/// Physical local-light caster iteration, including the global stock fallback.
#[derive(SystemParam)]
pub struct LocalShadowVisibility<'w, 's> {
    cuts: Option<ResMut<'w, ShadowCasterCuts>>,
    pages: SpatialPages<'w, 's>,
    all: Query<'w, 's, Caster, Filter>,
    exceptions: Query<'w, 's, Caster, (Filter, Exceptions)>,
    bounded: Query<'w, 's, Caster, (Filter, Bounded)>,
    visible: Query<'w, 's, &'static mut ViewVisibility>,
    queues: Local<'s, Parallel<Visible>>,
}

impl LocalShadowVisibility<'_, '_> {
    pub(crate) fn begin(&mut self) {
        if let Some(cuts) = self.cuts.as_deref_mut() {
            cuts.local_work.clear();
        }
    }
    pub(crate) fn end(&mut self) {
        if let Some(cuts) = self.cuts.as_deref_mut() {
            cuts.local.clear();
        }
    }

    pub(crate) fn check<'a>(
        &mut self,
        map: LocalShadowMap,
        frusta: &[Frustum],
        sphere: Sphere,
        layers: &RenderLayers,
        ranges: Option<&VisibleEntityRanges>,
        lod_origin: Option<Entity>,
        destinations: impl Iterator<Item = &'a mut VisibleMeshEntities>,
    ) {
        let light = PhysicalLight {
            frusta,
            sphere,
            layers,
            ranges,
            lod_origin,
        };
        let mask = ((1u16 << frusta.len()) - 1) as u8;
        let queues = &*self.queues;
        let cut = self
            .cuts
            .as_deref()
            .and_then(|cuts| cuts.local.get(&map))
            .filter(|c| {
                c.current(frusta)
                    && c.range_sphere
                        == Some(light.sphere.center.extend(light.sphere.radius).to_array())
            });
        if let Some(cut) = cut {
            self.exceptions.par_iter().for_each_init(
                || queues.borrow_local_mut(),
                |queue, item| {
                    queue.work.stock_visits += 1;
                    light.check(item, mask, queue);
                },
            );
            let bounded = &self.bounded;
            self.pages.visit(cut, mask, |_, members, mask, hit| {
                let mut queue = queues.borrow_local_mut();
                queue.work.hit_pages += usize::from(hit);
                queue.work.fallback_pages += usize::from(!hit);
                for &entity in members {
                    queue.work.member_visits += 1;
                    if let Ok(item) = bounded.get(entity) {
                        light.check(item, mask, &mut queue);
                    }
                }
            });
        } else {
            self.all.par_iter().for_each_init(
                || queues.borrow_local_mut(),
                |queue, item| {
                    queue.work.stock_visits += 1;
                    light.check(item, mask, queue);
                },
            );
        }

        let mut faces: smallvec::SmallVec<[&mut VisibleMeshEntities; 6]> = destinations.collect();
        for face in &mut faces {
            face.entities.clear();
        }
        let mut total = LocalShadowWork::default();
        for queue in self.queues.iter_mut() {
            total.stock_visits += queue.work.stock_visits;
            total.hit_pages += queue.work.hit_pages;
            total.fallback_pages += queue.work.fallback_pages;
            total.member_visits += queue.work.member_visits;
            total.frustum_tests += queue.work.frustum_tests;
            queue.work = Default::default();
            for (entity, mut lanes) in queue.hits.drain(..) {
                if let Ok(mut visibility) = self.visible.get_mut(entity) {
                    visibility.set_visible();
                }
                while lanes != 0 {
                    faces[lanes.trailing_zeros() as usize].entities.push(entity);
                    lanes &= lanes - 1;
                }
            }
        }
        for face in faces {
            face.shrink();
            face.entities.sort_unstable();
        }
        if let Some(cuts) = self.cuts.as_deref_mut() {
            cuts.local_work.insert(map, total);
        }
    }
}
