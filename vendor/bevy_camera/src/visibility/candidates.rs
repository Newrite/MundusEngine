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

/// A precomputed increase from a managed selection to its complete standby
/// selection. Recovery visits only the additionally requested entity IDs.
#[derive(Clone)]
pub struct CpuVisibilityRecovery {
    selected: CpuVisibilitySelection,
    standby: CpuVisibilitySelection,
    additions: Arc<[Entity]>,
}

impl CpuVisibilityRecovery {
    /// A recovery can add candidates, never subtract any previously admitted one.
    pub fn new(selected: CpuVisibilitySelection, standby: CpuVisibilitySelection) -> Option<Self> {
        if selected
            .candidates()
            .iter()
            .any(|id| standby.candidates().binary_search(id).is_err())
        {
            return None;
        }
        let additions = standby
            .candidates()
            .iter()
            .copied()
            .filter(|id| selected.candidates().binary_search(id).is_err())
            .collect();
        Some(Self {
            selected,
            standby,
            additions,
        })
    }

    /// Restore a completed visibility check before extraction, using the same
    /// inherited visibility, layers, range, frustum and class tests as the
    /// scheduled camera system. The union visibility bit is restored for mesh
    /// extraction, including when no other camera or light needed the source.
    pub fn restore(&self, world: &mut World, eye: Entity) -> Option<CpuVisibilitySelectionStats> {
        world
            .run_system_cached_with(restore_cpu_candidates, (eye, self.clone()))
            .ok()
            .flatten()
    }

    /// When the selection itself was replaced after the scheduled check,
    /// rebuild this eye from its current camera and candidate policy. This
    /// exceptional path visits the eye's complete CPU candidate population.
    pub fn restore_current(world: &mut World, eye: Entity) -> bool {
        world
            .run_system_cached_with(recheck_current, eye)
            .unwrap_or(false)
    }
}

fn recheck_current(
    In(eye): In<Entity>,
    mut views: Query<(
        &super::Camera,
        &super::Frustum,
        Option<&super::RenderLayers>,
        Has<super::NoCpuCulling>,
        Option<&CpuVisibilitySelection>,
        &mut super::VisibleEntities,
    )>,
    mut candidates: Query<
        (
            super::CpuVisibilityItem,
            Has<ManagedVisibilityCandidate>,
            Has<ListedVisibilityCandidate>,
        ),
        Without<super::NoCpuCulling>,
    >,
    ranges: Option<Res<super::VisibleEntityRanges>>,
) -> bool {
    let Ok((camera, frustum, layers, no_cpu_culling, selection, mut visible)) = views.get_mut(eye)
    else {
        return false;
    };
    if !camera.is_active {
        return false;
    }
    let view = super::CpuCandidateView {
        eye,
        frustum,
        mask: layers.unwrap_or_default(),
        no_cpu_culling,
        ranges: ranges.as_deref(),
    };
    visible.clear_all();
    for (item, managed, listed) in &mut candidates {
        let accepted = if let Some(selected) = selection {
            if managed {
                selected.candidates().binary_search(&item.0).is_ok()
            } else {
                !listed
            }
        } else {
            !listed
        };
        if accepted {
            view.check(&mut visible.entities, item);
        }
    }
    for class in visible.entities.values_mut() {
        class.sort_unstable();
    }
    true
}

fn restore_cpu_candidates(
    In((eye, recovery)): In<(Entity, CpuVisibilityRecovery)>,
    mut views: Query<(
        &super::Camera,
        &super::Frustum,
        Option<&super::RenderLayers>,
        Has<super::NoCpuCulling>,
        &mut CpuVisibilitySelection,
        &mut super::VisibleEntities,
    )>,
    mut candidates: Query<
        (super::CpuVisibilityItem, Has<ListedVisibilityCandidate>),
        (
            Without<super::NoCpuCulling>,
            With<ManagedVisibilityCandidate>,
        ),
    >,
    ranges: Option<Res<super::VisibleEntityRanges>>,
) -> Option<CpuVisibilitySelectionStats> {
    let (camera, frustum, layers, no_cpu_culling, mut selection, mut visible) =
        views.get_mut(eye).ok()?;
    if !camera.is_active || !selection.same_selection(&recovery.selected) {
        return None;
    }
    let view = super::CpuCandidateView {
        eye,
        frustum,
        mask: layers.unwrap_or_default(),
        no_cpu_culling,
        ranges: ranges.as_deref(),
    };
    let mut additions = super::TypeIdHashMap::default();
    let mut counts = CpuVisibilitySelectionStats {
        requested: recovery.additions.len(),
        ..Default::default()
    };
    for &id in recovery.additions.iter() {
        // Membership or archetype can change after the scheduled cull. Let
        // the caller restore the current full-eye policy in that case.
        let (item, listed) = candidates.get_mut(id).ok()?;
        if listed {
            counts.list_only_visits += 1;
        } else {
            counts.source_visits += 1;
        }
        view.check(&mut additions, item);
    }
    for (class, mut extra) in additions {
        let entities = visible.get_mut(class);
        entities.append(&mut extra);
        entities.sort_unstable();
        entities.dedup();
    }
    *selection = recovery.standby;
    Some(counts)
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

    #[test]
    fn replaced_selection_can_be_rechecked_for_one_eye_before_extraction() {
        let mut world = World::new();
        let main = camera(&mut world);
        let other = camera(&mut world);
        let source = candidate(&mut world, ManagedVisibilityCandidate);
        let alias = candidate(&mut world, ListedVisibilityCandidate);
        let ordinary = candidate(&mut world, ());
        world
            .entity_mut(main)
            .insert(CpuVisibilitySelection::new([alias]));
        assert!(CpuVisibilityRecovery::restore_current(&mut world, main));
        visible(&world, main, vec![alias, ordinary]);
        world.entity_mut(main).remove::<CpuVisibilitySelection>();
        assert!(CpuVisibilityRecovery::restore_current(&mut world, main));
        visible(&world, main, vec![source, ordinary]);
        visible(&world, other, vec![]);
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
    fn source_unmanaged_after_cull_requires_current_eye_recheck() {
        let mut world = World::new();
        let eye = camera(&mut world);
        let source = candidate(&mut world, ManagedVisibilityCandidate);
        let alias = candidate(&mut world, ListedVisibilityCandidate);
        let selected = CpuVisibilitySelection::new([alias]);
        let standby = CpuVisibilitySelection::new([source, alias]);
        let recovery = CpuVisibilityRecovery::new(selected.clone(), standby.clone()).unwrap();
        world.entity_mut(eye).insert(selected);
        schedule().run(&mut world);
        visible(&world, eye, vec![alias]);
        world.entity_mut(source).remove::<ManagedVisibilityCandidate>();
        assert!(recovery.restore(&mut world, eye).is_none());
        world.entity_mut(eye).insert(standby);
        assert!(CpuVisibilityRecovery::restore_current(&mut world, eye));
        visible(&world, eye, vec![source, alias]);
        assert!(world.get::<ViewVisibility>(source).unwrap().get());
    }

    #[test]
    fn sparse_recovery_checks_current_frustum_and_restores_global_visibility_before_extract() {
        let mut world = World::new();
        let main = camera(&mut world);
        let other = camera(&mut world);
        world.entity_mut(other).insert(RenderLayers::layer(1));
        let near = candidate(&mut world, ManagedVisibilityCandidate);
        let distant = candidate(
            &mut world,
            (
                ManagedVisibilityCandidate,
                Aabb::from_min_max(Vec3::splat(40.), Vec3::splat(42.)),
            ),
        );
        let proxy = candidate(&mut world, ListedVisibilityCandidate);
        let selected = CpuVisibilitySelection::new([proxy]);
        let full = CpuVisibilitySelection::new([near, proxy, distant]);
        let recovery = CpuVisibilityRecovery::new(selected.clone(), full.clone()).unwrap();
        assert!(CpuVisibilityRecovery::new(full.clone(), selected.clone()).is_none());
        let mut check = schedule();
        for moved in [false, true, false] {
            world.entity_mut(main).insert(selected.clone());
            let clip_from_world = if moved {
                Mat4::from_translation(Vec3::splat(-41.0))
            } else {
                Mat4::IDENTITY
            };
            world
                .entity_mut(main)
                .insert(Frustum(ViewFrustum::from_clip_from_world(&clip_from_world)));
            check.run(&mut world);
            visible(&world, main, vec![proxy]);
            assert!(!world.get::<ViewVisibility>(near).unwrap().get());
            let visits = recovery.restore(&mut world, main).unwrap();
            assert_eq!(
                (
                    visits.requested,
                    visits.source_visits,
                    visits.list_only_visits
                ),
                (2, 2, 0)
            );
            assert!(world.get::<ViewVisibility>(near).unwrap().get());
            let mut expected = vec![proxy, near];
            if moved {
                expected.push(distant);
            }
            visible(&world, main, expected);
            visible(&world, other, vec![]);
            assert!(
                world
                    .get::<CpuVisibilitySelection>(main)
                    .unwrap()
                    .same_selection(&full)
            );
            assert!(recovery.restore(&mut world, main).is_none());
        }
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
