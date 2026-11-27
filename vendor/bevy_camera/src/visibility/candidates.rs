//! Per-camera CPU visibility candidates for renderer-owned static representations.

use bevy_ecs::{entity::EntityHashSet, lifecycle::HookContext, prelude::*, world::DeferredWorld};
use std::{collections::BTreeMap, num::NonZeroU64, sync::Arc};

/// A CPU candidate whose visibility in a camera with a selection is decided by
/// that camera's retained list. Cameras without a selection still check this source.
#[derive(Component, Default)]
#[component(on_add = source_changed, on_remove = source_changed)]
pub struct ManagedVisibilityCandidate;

/// A representation checked only when included in a camera's selection. This
/// marker only affects CPU camera visibility. Use standard caster components
/// to express any independent shadow participation.
#[derive(Component, Default)]
#[require(ManagedVisibilityCandidate)]
#[component(on_add = source_changed, on_remove = source_changed)]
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

/// Disjoint retained sections of one camera's managed-candidate policy. The
/// renderer owns the partition. Unmanaged ordinary entities keep stock culling.
/// Install instead of a flat selection. Replacing a section leaves the other
/// candidate allocations and their contents untouched.
#[derive(Component, Default)]
pub struct CpuVisibilityScopes {
    footprints: BTreeMap<NonZeroU64, CpuVisibilitySelection>,
    additional: BTreeMap<NonZeroU64, CpuVisibilitySelection>,
    claimed: EntityHashSet,
    changed: EntityHashSet,
    unclaimed: EntityHashSet,
    initialized: bool,
    selected: BTreeMap<NonZeroU64, CpuVisibilitySelection>,
    staged: BTreeMap<NonZeroU64, CpuVisibilitySelection>,
    residual: BTreeMap<NonZeroU64, CpuVisibilitySelection>,
}

impl CpuVisibilityScopes {
    pub fn has_footprints(&self) -> bool {
        !self.footprints.is_empty()
    }
    /// Drop expired scope policy on camera owner withdrawal.
    pub fn clear(&mut self) {
        self.changed.extend(self.claimed.drain());
        self.footprints.clear();
        self.additional.clear();
        self.selected.clear();
        self.residual.clear();
        self.staged.clear();
    }
    pub fn get(&self, key: NonZeroU64) -> Option<&CpuVisibilitySelection> {
        self.selected.get(&key)
    }
    pub fn set(&mut self, key: NonZeroU64, value: CpuVisibilitySelection) {
        self.selected.insert(key, value);
    }
    /// Declare all ordinary source IDs owned by this section, including its
    /// ordinary residual. Each source can belong to only one section.
    pub fn set_footprint(&mut self, key: NonZeroU64, complete: &CpuVisibilitySelection) {
        if self
            .footprints
            .get(&key)
            .is_some_and(|old| old.same_selection(complete))
        {
            return;
        }
        if let Some(old) = self.footprints.insert(key, complete.clone()) {
            for &id in old.candidates() {
                self.claimed.remove(&id);
                self.changed.insert(id);
            }
        }
        for &id in complete.candidates() {
            self.claimed.insert(id);
            self.changed.insert(id);
        }
    }

    /// Commit a prepared replacement of this footprint using its exact changed
    /// members. The owner validates the complete roster and its delta before
    /// staging it. This check prevents a stale transaction from replacing a newer
    /// footprint without walking the common membership.
    pub fn replace_footprint(
        &mut self,
        key: NonZeroU64,
        expected: &CpuVisibilitySelection,
        complete: &CpuVisibilitySelection,
        added: &CpuVisibilitySelection,
        removed: &CpuVisibilitySelection,
    ) -> bool {
        let Some(old) = self.footprints.get_mut(&key) else {
            return false;
        };
        if !old.same_selection(expected) {
            return false;
        }
        *old = complete.clone();
        for &id in removed.candidates() {
            self.claimed.remove(&id);
            self.changed.insert(id);
        }
        for &id in added.candidates() {
            self.claimed.insert(id);
            self.changed.insert(id);
        }
        true
    }
    /// Grow or replace only an independently ordinary extension of an existing
    /// footprint. Its established covered source array is never read.
    pub fn set_additional_footprint(
        &mut self,
        key: NonZeroU64,
        added: Option<&CpuVisibilitySelection>,
    ) {
        if self
            .additional
            .get(&key)
            .zip(added)
            .is_some_and(|(old, new)| old.same_selection(new))
        {
            return;
        }
        if let Some(old) = self.additional.remove(&key) {
            for &id in old.candidates() {
                self.claimed.remove(&id);
                self.changed.insert(id);
            }
        }
        if let Some(added) = added {
            for &id in added.candidates() {
                self.claimed.insert(id);
                self.changed.insert(id);
            }
            self.additional.insert(key, added.clone());
        }
    }
    pub(super) fn unclaimed(&self) -> impl Iterator<Item = &Entity> {
        self.unclaimed.iter()
    }
    /// Additional list-only aliases waiting for independent preparation.
    /// Physical submission remains the renderer owner's responsibility.
    pub fn set_staged(&mut self, key: NonZeroU64, value: Option<&CpuVisibilitySelection>) {
        match value {
            Some(value)
                if self
                    .staged
                    .get(&key)
                    .is_none_or(|p| !p.same_selection(value)) =>
            {
                self.staged.insert(key, value.clone());
            }
            None => {
                self.staged.remove(&key);
            }
            _ => {}
        }
    }
    pub fn same_residual(&self, key: NonZeroU64, expected: &CpuVisibilitySelection) -> bool {
        self.residual.get(&key).map_or_else(
            || expected.candidates().is_empty(),
            |s| s.same_selection(expected),
        )
    }
    /// The independently ordinary portion of a mixed authored footprint.
    pub fn set_residual(&mut self, key: NonZeroU64, value: CpuVisibilitySelection) {
        if value.candidates().is_empty() {
            self.residual.remove(&key);
        } else if self
            .residual
            .get(&key)
            .is_none_or(|s| !s.same_selection(&value))
        {
            self.residual.insert(key, value);
        }
    }
    pub(super) fn sections(&self) -> impl Iterator<Item = &CpuVisibilitySelection> {
        self.selected
            .values()
            .chain(self.residual.values())
            .chain(self.staged.values())
    }

    pub(super) fn keyed_sections(
        &self,
    ) -> impl Iterator<
        Item = (
            NonZeroU64,
            CpuVisibilityScopeSection,
            &CpuVisibilitySelection,
        ),
    > {
        self.selected
            .iter()
            .map(|(&key, list)| (key, CpuVisibilityScopeSection::Selected, list))
            .chain(
                self.residual
                    .iter()
                    .map(|(&key, list)| (key, CpuVisibilityScopeSection::Residual, list)),
            )
            .chain(
                self.staged
                    .iter()
                    .map(|(&key, list)| (key, CpuVisibilityScopeSection::Staged, list)),
            )
    }
    /// Hand the section back to the ordinary managed remainder.
    pub fn remove(&mut self, key: NonZeroU64) {
        self.set_additional_footprint(key, None);
        if let Some(old) = self.footprints.remove(&key) {
            for &id in old.candidates() {
                self.claimed.remove(&id);
                self.changed.insert(id);
            }
        }
        self.selected.remove(&key);
        self.residual.remove(&key);
        self.staged.remove(&key);
    }
}

/// Installed by the opt-in scoped renderer. One bootstrap enumerates existing
/// stock markers, then per-entity lifecycle notifications maintain the index.
#[derive(Resource, Default)]
pub struct CpuVisibilityScopeStock {
    current: EntityHashSet,
    dirty: EntityHashSet,
    initialized: bool,
}

fn source_changed(mut world: DeferredWorld, context: HookContext) {
    if let Some(mut stock) = world.get_resource_mut::<CpuVisibilityScopeStock>() {
        if stock.initialized {
            stock.dirty.insert(context.entity);
        }
    }
}

/// Apply membership deltas after the owners have published their selections
/// and before scheduled CPU visibility. Only a new camera seeds from the
/// whole managed population. A held, excluded original has no per-frame visit.
pub fn update_cpu_visibility_scope_stock(
    mut stock: ResMut<CpuVisibilityScopeStock>,
    sources: Query<
        Entity,
        (
            With<ManagedVisibilityCandidate>,
            Without<ListedVisibilityCandidate>,
        ),
    >,
    mut views: Query<&mut CpuVisibilityScopes>,
) {
    if !stock.initialized {
        if views.is_empty() {
            return;
        }
        stock.current.extend(sources.iter());
        stock.initialized = true;
    }
    let stock = &mut *stock;
    for &id in &stock.dirty {
        if sources.contains(id) {
            stock.current.insert(id);
        } else {
            stock.current.remove(&id);
        }
    }
    for mut scope in &mut views {
        let scope = &mut *scope;
        if !scope.initialized {
            scope.unclaimed.extend(
                stock
                    .current
                    .iter()
                    .filter(|id| !scope.claimed.contains(*id))
                    .copied(),
            );
            scope.initialized = true;
        } else {
            for &id in scope.changed.iter().chain(stock.dirty.iter()) {
                if stock.current.contains(&id) && !scope.claimed.contains(&id) {
                    scope.unclaimed.insert(id);
                } else {
                    scope.unclaimed.remove(&id);
                }
            }
        }
        scope.changed.clear();
    }
    stock.dirty.clear();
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
            .run_system_cached_with(restore_cpu_candidates, (eye, None, self.clone()))
            .ok()
            .flatten()
    }

    /// Restore only one disjoint section, using the same stock culling checks.
    pub fn restore_scope(
        &self,
        world: &mut World,
        eye: Entity,
        key: NonZeroU64,
    ) -> Option<CpuVisibilitySelectionStats> {
        world
            .run_system_cached_with(restore_cpu_candidates, (eye, Some(key), self.clone()))
            .ok()
            .flatten()
    }

    /// Repair the explicitly affected physical IDs after a scoped membership
    /// or marker changed following culling. Other footprints' entities are
    /// never fetched. The caller supplies the union of old and new members.
    pub fn repair_members(
        world: &mut World,
        eye: Entity,
        affected: CpuVisibilitySelection,
    ) -> Option<usize> {
        world
            .run_system_cached_with(recheck_members, (eye, affected))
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
        Has<super::GpuFrustumView>,
        Option<&CpuVisibilitySelection>,
        Option<&CpuVisibilityScopes>,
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
    let Ok((camera, frustum, layers, no_cpu_culling, gpu_frustum, selection, scopes, mut visible)) =
        views.get_mut(eye)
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
        gpu_frustum,
        ranges: ranges.as_deref(),
    };
    visible.clear_all();
    for (item, managed, listed) in &mut candidates {
        let accepted = accepted_by_policy(item.0, managed, listed, selection, scopes);
        if accepted {
            view.check(&mut visible.entities, item);
        }
    }
    for class in visible.entities.values_mut() {
        class.sort_unstable();
    }
    true
}

fn accepted_by_policy(
    id: Entity,
    managed: bool,
    listed: bool,
    selection: Option<&CpuVisibilitySelection>,
    scopes: Option<&CpuVisibilityScopes>,
) -> bool {
    if let Some(scopes) = scopes.filter(|s| s.has_footprints()) {
        !managed
            || (!listed && !scopes.claimed.contains(&id))
            || scopes
                .sections()
                .any(|s| s.candidates().binary_search(&id).is_ok())
    } else if let Some(selected) = selection {
        if managed {
            selected.candidates().binary_search(&id).is_ok()
        } else {
            !listed
        }
    } else {
        !listed
    }
}
fn recheck_members(
    In((eye, affected)): In<(Entity, CpuVisibilitySelection)>,
    mut views: Query<(
        &super::Camera,
        &super::Frustum,
        Option<&super::RenderLayers>,
        Has<super::NoCpuCulling>,
        Has<super::GpuFrustumView>,
        Option<&CpuVisibilitySelection>,
        Option<&CpuVisibilityScopes>,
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
) -> Option<usize> {
    let (camera, frustum, layers, no_cpu_culling, gpu_frustum, flat, scopes, mut visible) =
        views.get_mut(eye).ok()?;
    if !camera.is_active {
        return None;
    }
    for class in visible.entities.values_mut() {
        for id in affected.candidates() {
            if let Ok(index) = class.binary_search(id) {
                class.remove(index);
            }
        }
    }
    let view = super::CpuCandidateView {
        eye,
        frustum,
        mask: layers.unwrap_or_default(),
        no_cpu_culling,
        gpu_frustum,
        ranges: ranges.as_deref(),
    };
    let mut additions = super::TypeIdHashMap::default();
    for &id in affected.candidates() {
        if let Ok((item, managed, listed)) = candidates.get_mut(id)
            && accepted_by_policy(id, managed, listed, flat, scopes)
        {
            view.check(&mut additions, item);
        }
    }
    insert_checked(&mut visible, additions);
    Some(affected.candidates().len())
}

fn restore_cpu_candidates(
    In((eye, key, recovery)): In<(Entity, Option<NonZeroU64>, CpuVisibilityRecovery)>,
    mut views: Query<(
        &super::Camera,
        &super::Frustum,
        Option<&super::RenderLayers>,
        Has<super::NoCpuCulling>,
        Has<super::GpuFrustumView>,
        Option<&mut CpuVisibilitySelection>,
        Option<&mut CpuVisibilityScopes>,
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
    let (camera, frustum, layers, no_cpu_culling, gpu_frustum, mut flat, mut scopes, mut visible) =
        views.get_mut(eye).ok()?;
    let selection = match key {
        Some(key) => scopes.as_deref_mut()?.selected.get_mut(&key)?,
        None if scopes.as_deref().is_none_or(|s| !s.has_footprints()) => flat.as_deref_mut()?,
        None => return None,
    };
    if !camera.is_active || !selection.same_selection(&recovery.selected) {
        return None;
    }
    let view = super::CpuCandidateView {
        eye,
        frustum,
        mask: layers.unwrap_or_default(),
        no_cpu_culling,
        gpu_frustum,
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
    insert_checked(&mut visible, additions);
    *selection = recovery.standby;
    Some(counts)
}

// Scheduled visibility keeps each class sorted. Sparse recovery touches
// only the affected keys without iterating siblings' original candidates.
fn insert_checked(
    visible: &mut super::VisibleEntities,
    additions: super::TypeIdHashMap<Vec<Entity>>,
) {
    for (class, extra) in additions {
        let entities = visible.get_mut(class);
        for id in extra {
            if let Err(index) = entities.binary_search(&id) {
                entities.insert(index, id);
            }
        }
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

impl CpuVisibilitySelectionStats {
    pub(super) fn add(&mut self, other: Self) {
        self.requested += other.requested;
        self.source_visits += other.source_visits;
        self.list_only_visits += other.list_only_visits;
    }

    /// Requested IDs that did not resolve to a current CPU-managed candidate.
    pub fn denied(self) -> usize {
        self.requested
            .saturating_sub(self.source_visits.saturating_add(self.list_only_visits))
    }
}

/// Each list has its own work even when a camera owns several lists or roots.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CpuVisibilityScopeSection {
    /// The current list selected by the representation owner.
    Selected,
    /// Ordinary candidates inside the scope that remain independent.
    Residual,
    /// Additional representatives still being prepared.
    Staged,
}

/// Executed direct candidate checks for one declared list.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CpuVisibilityScopeVisit {
    /// The owner's retained scope key.
    pub key: NonZeroU64,
    /// Which list supplied the candidate IDs.
    pub section: CpuVisibilityScopeSection,
    /// ID requests and resolved source and representative visits.
    pub stats: CpuVisibilitySelectionStats,
}

/// Opt-in breakdown of the actual direct candidate check for one camera.
/// Stock-parallel reconciliation outside the selected lists has separate
/// ownership and is not included. Read before a later explicit recovery pass.
#[derive(Component, Default)]
pub struct CpuVisibilityScopeStats {
    pub(super) sections: Vec<CpuVisibilityScopeVisit>,
    pub(super) unclaimed: Option<CpuVisibilitySelectionStats>,
}

impl CpuVisibilityScopeStats {
    /// Keyed lists in the order they were checked.
    pub fn sections(&self) -> &[CpuVisibilityScopeVisit] {
        &self.sections
    }

    /// Managed IDs outside every owner's declared footprint.
    pub fn unclaimed(&self) -> Option<CpuVisibilitySelectionStats> {
        self.unclaimed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Camera,
        primitives::{Aabb, Frustum, Sphere},
        visibility::{
            GpuFrustumCandidate, GpuFrustumView, InheritedVisibility, NoCpuCulling, NoFrustumCulling,
            RenderLayers, ViewVisibility, VisibilityClass, VisibilityRange, VisibleEntities,
            VisibleEntityRanges, check_visibility_cpu_culling, mark_newly_hidden_entities_invisible,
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
    fn resident_gpu_candidates_keep_layers_and_scope_without_camera_frustum_transitions() {
        let mut world = World::new();
        let resident = camera(&mut world);
        let stock = camera(&mut world);
        let outside = Aabb::from_min_max(
            Vec3::new(4.0, -0.1, 0.1),
            Vec3::new(5.0, 0.1, 0.2),
        );
        let retained = candidate(
            &mut world,
            (GpuFrustumCandidate, ManagedVisibilityCandidate, outside),
        );
        let excluded = candidate(
            &mut world,
            (GpuFrustumCandidate, ManagedVisibilityCandidate, outside),
        );
        let other_layer = candidate(
            &mut world,
            (GpuFrustumCandidate, RenderLayers::layer(1), outside),
        );
        let hidden = candidate(&mut world, (GpuFrustumCandidate, outside));
        world.entity_mut(hidden).insert(InheritedVisibility::HIDDEN);
        world.entity_mut(resident).insert((
            GpuFrustumView,
            CpuVisibilitySelection::new([retained]),
        ));

        let mut schedule = schedule();
        schedule.run(&mut world);
        visible(&world, resident, vec![retained]);
        visible(&world, stock, vec![]);

        let moved = Frustum(ViewFrustum::from_clip_from_world(&Mat4::from_translation(
            Vec3::new(-4.5, 0.0, 0.0),
        )));
        world.entity_mut(resident).insert(moved);
        world.entity_mut(stock).insert(moved);
        schedule.run(&mut world);
        visible(&world, resident, vec![retained]);
        visible(&world, stock, vec![retained, excluded]);

        world
            .entity_mut(resident)
            .insert(CpuVisibilitySelection::new([excluded]));
        assert!(CpuVisibilityRecovery::restore_current(&mut world, resident));
        visible(&world, resident, vec![excluded]);
        visible(&world, stock, vec![retained, excluded]);
        assert!(world.get::<ViewVisibility>(other_layer).is_some_and(|vis| !vis.get()));
    }

    #[test]
    fn measured_scope_keeps_selected_residual_staged_denied_and_unclaimed_distinct() {
        let mut world = World::new();
        world.init_resource::<CpuVisibilityScopeStock>();
        let eye = camera(&mut world);
        let source = candidate(&mut world, ManagedVisibilityCandidate);
        let residual = candidate(&mut world, ManagedVisibilityCandidate);
        let unclaimed = candidate(&mut world, ManagedVisibilityCandidate);
        let alias = candidate(&mut world, ListedVisibilityCandidate);
        let staged = candidate(&mut world, ListedVisibilityCandidate);
        let key = NonZeroU64::MIN;
        let mut scopes = CpuVisibilityScopes::default();
        scopes.set_footprint(key, &CpuVisibilitySelection::new([source, residual]));
        scopes.set(
            key,
            CpuVisibilitySelection::new([alias, Entity::PLACEHOLDER]),
        );
        scopes.set_residual(key, CpuVisibilitySelection::new([residual]));
        scopes.set_staged(key, Some(&CpuVisibilitySelection::new([staged])));
        world
            .entity_mut(eye)
            .insert((scopes, CpuVisibilityScopeStats::default()));
        let mut schedule = schedule();
        schedule
            .add_systems(update_cpu_visibility_scope_stock.before(check_visibility_cpu_culling));
        schedule.run(&mut world);
        visible(&world, eye, vec![alias, residual, staged, unclaimed]);
        let measured = world.get::<CpuVisibilityScopeStats>(eye).unwrap();
        let [selected, residual_work, staged_work] = measured.sections() else {
            panic!("expected three distinct lists");
        };
        assert_eq!(selected.section, CpuVisibilityScopeSection::Selected);
        assert_eq!(selected.stats.denied(), 1);
        assert_eq!(selected.stats.list_only_visits, 1);
        assert_eq!(residual_work.section, CpuVisibilityScopeSection::Residual);
        assert_eq!(residual_work.stats.source_visits, 1);
        assert_eq!(staged_work.section, CpuVisibilityScopeSection::Staged);
        assert_eq!(staged_work.stats.list_only_visits, 1);
        assert_eq!(measured.unclaimed().unwrap().source_visits, 1);
        let aggregate = *world.get::<CpuVisibilitySelectionStats>(eye).unwrap();
        assert_eq!(
            (
                aggregate.requested,
                aggregate.source_visits,
                aggregate.list_only_visits
            ),
            (5, 2, 2)
        );

        world.entity_mut(eye).remove::<CpuVisibilityScopeStats>();
        schedule.run(&mut world);
        visible(&world, eye, vec![alias, residual, staged, unclaimed]);
        assert_eq!(
            *world.get::<CpuVisibilitySelectionStats>(eye).unwrap(),
            aggregate
        );
    }

    #[test]
    fn scoped_recovery_visits_only_local_additions_and_keeps_external_stock() {
        let mut world = World::new();
        world.init_resource::<CpuVisibilityScopeStock>();
        let eye = camera(&mut world);
        let other = camera(&mut world);
        let [sa, sb, near, external] =
            std::array::from_fn(|_| candidate(&mut world, ManagedVisibilityCandidate));
        let [a, b] = std::array::from_fn(|_| candidate(&mut world, ListedVisibilityCandidate));
        let (one, two) = (NonZeroU64::MIN, NonZeroU64::new(2).unwrap());
        let selected_a = CpuVisibilitySelection::new([a]);
        let selected_b = CpuVisibilitySelection::new([b]);
        let recovery =
            CpuVisibilityRecovery::new(selected_a.clone(), CpuVisibilitySelection::new([a, sa]))
                .unwrap();
        let mut scopes = CpuVisibilityScopes::default();
        scopes.set_footprint(one, &CpuVisibilitySelection::new([sa, near]));
        scopes.set_footprint(two, &CpuVisibilitySelection::new([sb]));
        scopes.set(one, selected_a);
        scopes.set(two, selected_b.clone());
        scopes.set_residual(one, CpuVisibilitySelection::new([near]));
        world.entity_mut(eye).insert(scopes);
        let mut schedule = schedule();
        schedule
            .add_systems(update_cpu_visibility_scope_stock.before(check_visibility_cpu_culling));
        schedule.run(&mut world);
        visible(&world, eye, vec![a, b, near, external]);
        visible(&world, other, vec![sa, sb, near, external]);
        assert_eq!(
            world
                .get::<CpuVisibilitySelectionStats>(eye)
                .unwrap()
                .source_visits,
            2
        );
        let visits = recovery.restore_scope(&mut world, eye, one).unwrap();
        assert_eq!((visits.requested, visits.source_visits), (1, 1));
        visible(&world, eye, vec![a, sa, b, near, external]);
        assert!(
            world
                .get::<CpuVisibilityScopes>(eye)
                .unwrap()
                .get(two)
                .unwrap()
                .same_selection(&selected_b)
        );
        // Membership removed after the cull: re-test just the departed source
        // and alias without enumerating either the sibling or external stock.
        world.entity_mut(sa).remove::<ManagedVisibilityCandidate>();
        assert_eq!(
            CpuVisibilityRecovery::repair_members(
                &mut world,
                eye,
                CpuVisibilitySelection::new([sa, a])
            ),
            Some(2)
        );
        visible(&world, eye, vec![a, sa, b, near, external]);
        let newcomer = candidate(&mut world, ManagedVisibilityCandidate);
        world.entity_mut(external).insert(ListedVisibilityCandidate);
        schedule.run(&mut world);
        visible(&world, eye, vec![a, sa, b, near, newcomer]);
        world
            .entity_mut(external)
            .remove::<ListedVisibilityCandidate>();
        schedule.run(&mut world);
        visible(&world, eye, vec![a, sa, b, near, newcomer, external]);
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
        world
            .entity_mut(source)
            .remove::<ManagedVisibilityCandidate>();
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
