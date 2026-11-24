//! Per-camera CPU visibility candidates for renderer-owned static representations.

use bevy_ecs::prelude::*;
use std::sync::Arc;

/// A CPU candidate whose visibility in a camera with a selection is decided by
/// that camera's retained list. Cameras without a selection still check this source.
#[derive(Component, Default)]
pub struct ManagedVisibilityCandidate;

/// A representation checked only when included in a camera's selection. This
/// marker only affects CPU camera visibility. Use standard caster components
/// to express any independent shadow participation.
#[derive(Component, Default)]
#[require(ManagedVisibilityCandidate)]
pub struct ListedVisibilityCandidate;

/// Complete set of managed candidates for one camera. Replace the component
/// before the CPU visibility check when the representation owner commits a
/// new frontier. Unmanaged candidates continue through ordinary visibility.
///
/// The caller owns source coverage, readiness, and withdrawal. An empty set
/// admits no managed candidates. Removing the component restores source
/// enumeration. Missing entities, unmanaged entities and GPU-only candidates
/// are ignored. The caller must use current world entity identifiers.
#[derive(Component, Default, Clone)]
pub struct CpuVisibilitySelection {
    candidates: Arc<[Entity]>,
}

impl CpuVisibilitySelection {
    /// Constructs the retained list once, coalescing duplicate entity IDs.
    pub fn new(candidates: impl IntoIterator<Item = Entity>) -> Self {
        let mut candidates = Vec::from_iter(candidates);
        candidates.sort_unstable();
        candidates.dedup();
        Self {
            candidates: candidates.into(),
        }
    }

    /// Whether two components share the same retained candidate allocation.
    pub fn same_selection(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.candidates, &other.candidates)
    }

    /// The unique managed candidate IDs requested by this camera's owner.
    pub fn candidates(&self) -> &[Entity] {
        &self.candidates
    }
}

/// Optional per-camera evidence from the most recent CPU visibility check.
/// Counts direct selected visits before visibility tests, including candidates
/// rejected by those tests. Unmanaged enumeration is outside this counter.
/// Inactive cameras and cameras without a selection report zero.
#[derive(Component, Default, Clone, Copy, PartialEq, Eq, Debug)]
pub struct CpuVisibilitySelectionStats {
    /// Number of unique entity IDs requested.
    pub requested: usize,
    /// Number of existing managed source candidates visited.
    pub source_visits: usize,
    /// Number of existing list-only representatives visited.
    pub list_only_visits: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Camera,
        primitives::{Aabb, Frustum, Sphere},
        visibility::{
            InheritedVisibility, NoCpuCulling, NoFrustumCulling, RenderLayers, ViewVisibility,
            VisibilityClass, VisibilityRange, VisibleEntities, VisibleEntityRanges,
            check_visibility_cpu_culling, mark_newly_hidden_entities_invisible,
            reset_view_visibility,
        },
    };
    use bevy_math::{Mat4, Vec3, Vec3A};
    use bevy_shape::ViewFrustum;
    use bevy_transform::components::GlobalTransform;
    use core::any::TypeId;

    struct DrawClass;

    fn candidate(world: &mut World, components: impl Bundle) -> Entity {
        world
            .spawn((
                VisibilityClass(smallvec::smallvec![TypeId::of::<DrawClass>()]),
                InheritedVisibility::VISIBLE,
                ViewVisibility::HIDDEN,
                GlobalTransform::IDENTITY,
                components,
            ))
            .id()
    }

    fn camera(world: &mut World) -> Entity {
        world
            .spawn((
                Camera::default(),
                Frustum(ViewFrustum::from_clip_from_world(&Mat4::IDENTITY)),
                VisibleEntities::default(),
                CpuVisibilitySelectionStats::default(),
            ))
            .id()
    }

    fn visible(world: &World, camera: Entity, mut expected: Vec<Entity>) {
        expected.sort_unstable();
        assert_eq!(
            world
                .get::<VisibleEntities>(camera)
                .unwrap()
                .get(TypeId::of::<DrawClass>()),
            expected
        );
    }

    fn schedule() -> Schedule {
        bevy_app::TaskPoolOptions::default().create_default_pools();
        let mut schedule = Schedule::default();
        schedule.add_systems(
            (
                reset_view_visibility,
                check_visibility_cpu_culling,
                mark_newly_hidden_entities_invisible,
            )
                .chain(),
        );
        schedule
    }

    #[test]
    fn selected_camera_visits_only_retained_representatives_while_other_camera_keeps_sources() {
        let mut world = World::new();
        let primary = camera(&mut world);
        let other = camera(&mut world);
        let dynamic = candidate(&mut world, ());
        let source = candidate(&mut world, ManagedVisibilityCandidate);
        let representative = candidate(&mut world, ListedVisibilityCandidate);
        let gpu = candidate(&mut world, (ManagedVisibilityCandidate, NoCpuCulling));
        let stale = candidate(&mut world, ManagedVisibilityCandidate);
        world.despawn(stale);
        world
            .entity_mut(primary)
            .insert(CpuVisibilitySelection::new([
                stale,
                representative,
                representative,
                gpu,
                dynamic,
            ]));
        let mut schedule = schedule();
        schedule.run(&mut world);
        visible(&world, primary, vec![dynamic, representative]);
        visible(&world, other, vec![dynamic, source]);
        assert!(world.get::<ViewVisibility>(source).unwrap().get());
        assert_eq!(
            *world.get::<CpuVisibilitySelectionStats>(primary).unwrap(),
            CpuVisibilitySelectionStats {
                requested: 4,
                source_visits: 0,
                list_only_visits: 1,
            }
        );

        world
            .entity_mut(primary)
            .insert(CpuVisibilitySelection::new([source]));
        schedule.run(&mut world);
        visible(&world, primary, vec![dynamic, source]);
        visible(&world, other, vec![dynamic, source]);
        assert!(!world.get::<ViewVisibility>(representative).unwrap().get());
        assert_eq!(
            world
                .get::<CpuVisibilitySelectionStats>(primary)
                .unwrap()
                .source_visits,
            1
        );

        world
            .entity_mut(primary)
            .insert(CpuVisibilitySelection::default());
        schedule.run(&mut world);
        visible(&world, primary, vec![dynamic]);
        visible(&world, other, vec![dynamic, source]);
        world.entity_mut(primary).remove::<CpuVisibilitySelection>();
        schedule.run(&mut world);
        visible(&world, primary, vec![dynamic, source]);
        assert_eq!(
            *world.get::<CpuVisibilitySelectionStats>(primary).unwrap(),
            CpuVisibilitySelectionStats::default()
        );
    }

    #[test]
    fn admitted_candidates_obey_stock_visibility_checks() {
        let mut world = World::new();
        world.init_resource::<VisibleEntityRanges>();
        let selected = camera(&mut world);
        let ordinary = camera(&mut world);
        let admitted = candidate(&mut world, ManagedVisibilityCandidate);
        let hidden = candidate(&mut world, ManagedVisibilityCandidate);
        world.entity_mut(hidden).insert(InheritedVisibility::HIDDEN);
        let layer = candidate(
            &mut world,
            (ManagedVisibilityCandidate, RenderLayers::layer(1)),
        );
        let range = candidate(
            &mut world,
            (ManagedVisibilityCandidate, VisibilityRange::default()),
        );
        let far_aabb = Aabb::from_min_max(Vec3::splat(40.0), Vec3::splat(42.0));
        let outside = candidate(&mut world, (ManagedVisibilityCandidate, far_aabb));
        let sphere = candidate(
            &mut world,
            (
                ManagedVisibilityCandidate,
                Sphere {
                    center: Vec3A::splat(40.0),
                    radius: 1.0,
                },
            ),
        );
        let unculled = candidate(
            &mut world,
            (ManagedVisibilityCandidate, far_aabb, NoFrustumCulling),
        );
        world
            .entity_mut(selected)
            .insert(CpuVisibilitySelection::new([
                admitted, hidden, layer, range, outside, sphere, unculled,
            ]));
        let mut schedule = schedule();
        schedule.run(&mut world);
        for view in [selected, ordinary] {
            visible(&world, view, vec![admitted, unculled]);
        }
        assert_eq!(
            world
                .get::<CpuVisibilitySelectionStats>(selected)
                .unwrap()
                .source_visits,
            7
        );

        for view in [selected, ordinary] {
            world.entity_mut(view).insert(NoCpuCulling);
        }
        schedule.run(&mut world);
        for view in [selected, ordinary] {
            visible(&world, view, vec![admitted, outside, sphere, unculled]);
        }
    }
}
