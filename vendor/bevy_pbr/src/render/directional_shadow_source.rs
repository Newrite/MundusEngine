//! Pre-queue ownership of a directional shadow attachment with complete static depth.

use crate::{
    ExtractedDirectionalLight, LightEntity, PlanarWaterCapture, PlanarWaterReceiver, Shadow,
    ShadowMaskBypass, ShadowOverlayView, SpecializedShadowMaterialPipelineCache, ViewLightEntities,
    ViewShadowBindings,
};
use bevy_diagnostic::FrameCount;
use bevy_ecs::prelude::*;
use bevy_math::Vec3;
use bevy_platform::collections::{HashMap, HashSet};
use bevy_render::{
    camera::ExtractedCamera,
    render_phase::{TrackedRenderPass, ViewBinnedRenderPhases},
    render_resource::{BindGroup, RenderPipeline, TextureId},
    sync_world::{MainEntity, MainEntityHashMap},
    view::{ExtractedView, NoIndirectDrawing, RetainedViewEntity},
};
use core::num::{NonZeroU32, NonZeroU64};
use std::sync::Arc;

/// The immutable entity pairs represented by the completed static depth.
/// The producer certifies complete coverage, current source revisions, and
/// compatible per-view caster geometry, material and layers.
pub type CoveredShadowCasters = MainEntityHashMap<Entity>;

/// Identity of a completed shared static depth generation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StaticShadowDepthGeneration {
    pub revision: NonZeroU64,
    pub atlas: TextureId,
    pub rays: [u32; 3],
}

/// A ready seed for one exact direct C2 or C3 attachment. Its bind group must
/// retain the completed source and immutable per-view resolve data.
/// The seed pipeline writes reverse-Z depth with no color output.
pub struct StaticShadowSeed {
    pub view: ShadowOverlayView,
    pub covered: Arc<CoveredShadowCasters>,
    pub pipeline: RenderPipeline,
    pub inputs: BindGroup,
    pub tiles: NonZeroU32,
}

impl StaticShadowSeed {
    fn matches_view(&self, world: &World, camera: Entity, rays: [u32; 3]) -> bool {
        let Some(eye) = world.get::<ExtractedView>(camera) else {
            return false;
        };
        let cascade = self.view.retained.subview_index;
        matches!(cascade, 2 | 3)
            && !self.covered.is_empty()
            && self.view.retained.auxiliary_entity == Some(eye.retained_view_entity.main_entity)
            && eye.retained_view_entity.auxiliary_entity.is_none()
            && world.get::<NoIndirectDrawing>(self.view.view).is_some()
            && world
                .get::<ViewLightEntities>(camera)
                .is_some_and(|views| views.lights.contains(&self.view.view))
            && world
                .get::<ViewShadowBindings>(camera)
                .is_some_and(|bindings| {
                    bindings.directional_light_depth_texture.id() == self.view.stock_texture
                })
            && world
                .get_resource::<ViewBinnedRenderPhases<Shadow>>()
                .is_some_and(|phases| phases.get(&self.view.retained).is_some())
            && world
                .get_resource::<SpecializedShadowMaterialPipelineCache>()
                .is_some_and(|cache| cache.contains_key(&self.view.retained))
            && world
                .get_resource::<ShadowMaskBypass>()
                .is_none_or(|diagnostic| diagnostic.view != Some(self.view.retained))
            && ShadowOverlayView::current(world, self.view.view).as_ref() == Some(&self.view)
            && matches!(
                world.get::<LightEntity>(self.view.view),
                Some(LightEntity::Directional { light_entity, cascade_index })
                    if *cascade_index == cascade as usize
                        && world.get::<ExtractedDirectionalLight>(*light_entity)
                        .is_some_and(|light| light.shadow_maps_enabled
                            && light.soft_shadow_size.unwrap_or_default() == 0.
                            && (light.transform.rotation() * Vec3::NEG_Z).to_array().map(f32::to_bits) == rays)
            )
    }

    fn matches_offer(
        &self,
        world: &World,
        primary_camera: Entity,
        camera: Entity,
        generation: StaticShadowDepthGeneration,
        frame: u32,
    ) -> bool {
        self.view.frame == frame
            && generation.atlas != self.view.stock_texture
            && self.matches_view(world, camera, generation.rays)
            && (camera == primary_camera || linked_planar_camera(world, primary_camera, camera))
    }

    /// Record this seed's exact depth resolve (also used to inspect a committed seed in isolation).
    pub fn record<'pass>(&'pass self, pass: &mut TrackedRenderPass<'pass>) {
        pass.set_render_pipeline(&self.pipeline);
        pass.set_bind_group(0, &self.inputs, &[]);
        pass.draw(0..6, 0..self.tiles.get());
    }
}

#[derive(Default, Resource)]
pub struct StaticShadowPlans {
    pending: Option<PlanSet>,
    queued: Option<PlanSet>,
    committed_frame: Option<u32>,
}

struct PlanSet {
    frame: u32,
    views: HashMap<Entity, (StaticShadowSeed, StaticShadowDepthGeneration)>,
}

/// The completed depth generation and resolve for one physical shadow view.
pub struct StaticShadowViewOffer {
    pub camera: Entity,
    pub generation: StaticShadowDepthGeneration,
    pub seed: StaticShadowSeed,
}

/// Verify the current reciprocal camera owners and their exact render targets.
pub fn linked_planar_camera(world: &World, primary: Entity, mirror: Entity) -> bool {
    let primary = world.get_entity(primary).ok();
    let mirror = world.get_entity(mirror).ok();
    let views = primary.zip(mirror).and_then(|(primary, mirror)| {
        Some(((primary.get()?, primary.get()?, primary.get()?),
              (mirror.get()?, mirror.get()?, mirror.get()?)))
    });
    views.is_some_and(|(primary, mirror)| linked_planar_views(primary, mirror))
}

pub(super) fn linked_planar_views(
    (receiver, primary_view, primary_camera): (&PlanarWaterReceiver, &ExtractedView, &ExtractedCamera),
    (capture, mirror_view, mirror_camera): (&PlanarWaterCapture, &ExtractedView, &ExtractedCamera),
) -> bool {
    let link = receiver.0;
    let target = crate::opaque_snapshot::eye_target;
    let owner = |view: &ExtractedView| {
        let view = view.retained_view_entity;
        view.auxiliary_entity.is_none().then_some(view.main_entity.id())
    };
    capture.0 == link
        && link.plane_height.is_finite()
        && link.eye != link.mirror
        && owner(primary_view) == Some(link.eye)
        && owner(mirror_view) == Some(link.mirror)
        && target(primary_camera) == Some(link.eye_target)
        && target(mirror_camera) == Some(crate::WaterEyeTarget::Image(link.mirror_target))
}

/// Resolve the unique current reflected camera of this actual primary view.
pub fn linked_planar_shadow_camera(world: &mut World, primary: Entity) -> Option<Entity> {
    let link = world.get::<PlanarWaterReceiver>(primary)?.0;
    let mut cameras = world.query::<(Entity, &PlanarWaterCapture)>();
    let mut matches = cameras
        .iter(world)
        .filter_map(|(camera, capture)| (capture.0 == link).then_some(camera));
    let mirror = matches.next()?;
    (matches.next().is_none() && linked_planar_camera(world, primary, mirror)).then_some(mirror)
}

/// Offer the complete C2 and C3 sources for a primary camera and its linked
/// planar camera in one call before QueueMeshes. Each physical view owns its
/// own generation. A missing, rejected or conflicting view queues stock.
/// The producer owns mesh/material freshness and completed generation lifetime
/// through recording. Returns the admitted physical shadow views for this frame.
pub fn offer_static_shadow_depths(
    world: &mut World,
    primary_camera: Entity,
    offers: impl IntoIterator<Item = StaticShadowViewOffer>,
) -> Vec<Entity> {
    let Some(frame) = replace_offer(world, primary_camera) else {
        return Vec::new();
    };
    let views = collect_view_offers(offers.into_iter().filter_map(|offer| {
        offer
            .seed
            .matches_offer(world, primary_camera, offer.camera, offer.generation, frame)
            .then_some((offer.seed.view.view, (offer.seed, offer.generation)))
    }));
    let mut accepted: Vec<_> = views.keys().copied().collect();
    accepted.sort_unstable();
    publish_offer(world, frame, views);
    accepted
}

fn collect_view_offers<T>(offers: impl Iterator<Item = (Entity, T)>) -> HashMap<Entity, T> {
    let mut views = HashMap::new();
    let mut conflicting = HashSet::new();
    for (view, offer) in offers {
        if !conflicting.contains(&view) && views.insert(view, offer).is_some() {
            views.remove(&view);
            conflicting.insert(view);
        }
    }
    views
}

/// Check the legacy C3 offer before composing the frame's complete shadow plan.
/// A supplied mirror must validate with the primary. An absent mirror permits
/// a primary-only offer. This check does not change the pending or queued plan.
pub fn validate_static_shadow_c3_pair(
    world: &World,
    generation: StaticShadowDepthGeneration,
    primary_camera: Entity,
    primary: &StaticShadowSeed,
    mirror: Option<&(Entity, StaticShadowSeed)>,
) -> bool {
    let Some(frame) = world.get_resource::<FrameCount>().map(|frame| frame.0) else {
        return false;
    };
    if world
        .get_resource::<StaticShadowPlans>()
        .is_some_and(|plans| plans.committed_frame == Some(frame))
        || world.get::<PlanarWaterCapture>(primary_camera).is_some()
        || primary.view.retained.subview_index != 3
        || !primary.matches_offer(world, primary_camera, primary_camera, generation, frame)
    {
        return false;
    }
    mirror.is_none_or(|(camera, seed)| {
        *camera != primary_camera
            && seed.view.retained.subview_index == 3
            && seed.view.retained.main_entity == primary.view.retained.main_entity
            && seed.view.view != primary.view.view
            && seed.matches_offer(world, primary_camera, *camera, generation, frame)
    })
}

/// Offer a single C3 source for the primary and optionally its linked planar
/// camera. The pair shares a generation and is admitted or rejected together.
///
/// The producer owns mesh/material freshness, complete fallback for every
/// omitted caster, and content/texture generations until recording.
/// QueueMeshes commits the whole frame's offer before filtering any phase.
pub fn offer_static_shadow_depth(
    world: &mut World,
    generation: StaticShadowDepthGeneration,
    primary_camera: Entity,
    primary: StaticShadowSeed,
    mirror: Option<(Entity, StaticShadowSeed)>,
) -> bool {
    if !withdraw_static_shadow_depth(world)
        || !validate_static_shadow_c3_pair(
            world,
            generation,
            primary_camera,
            &primary,
            mirror.as_ref(),
        )
    {
        return false;
    }
    let frame = primary.view.frame;
    let views = [Some(primary), mirror.map(|(_, seed)| seed)]
        .into_iter()
        .flatten()
        .map(|seed| (seed.view.view, (seed, generation)))
        .collect();
    publish_offer(world, frame, views);
    true
}

fn replace_offer(world: &mut World, primary_camera: Entity) -> Option<u32> {
    if !withdraw_static_shadow_depth(world)
        || world.get::<PlanarWaterCapture>(primary_camera).is_some()
    {
        return None;
    }
    Some(world.resource::<FrameCount>().0)
}

fn publish_offer(
    world: &mut World,
    frame: u32,
    views: HashMap<Entity, (StaticShadowSeed, StaticShadowDepthGeneration)>,
) {
    world.resource_mut::<StaticShadowPlans>().pending =
        (!views.is_empty()).then_some(PlanSet { frame, views });
}

/// Clear the current pre-queue offer, including when its producer has revoked
/// a generation. Once QueueMeshes commits, the queued source is immutable.
pub fn withdraw_static_shadow_depth(world: &mut World) -> bool {
    let Some(frame) = world.get_resource::<FrameCount>().map(|frame| frame.0) else {
        return false;
    };
    world.init_resource::<StaticShadowPlans>();
    let mut plans = world.resource_mut::<StaticShadowPlans>();
    if plans.committed_frame == Some(frame) {
        return false;
    }
    plans.pending = None;
    true
}

/// Retain old membership by retained view identity. Use pointer identity
/// to keep the unchanged frame off the membership diff path.
#[derive(Default)]
pub struct ShadowQueueCoverage {
    previous: HashMap<RetainedViewEntity, Arc<CoveredShadowCasters>>,
    seen: Vec<RetainedViewEntity>,
}

impl ShadowQueueCoverage {
    pub(super) fn keep(&mut self, view: RetainedViewEntity) {
        if self.previous.contains_key(&view) {
            self.seen.push(view);
        }
    }

    pub(super) fn update(
        &mut self,
        view: RetainedViewEntity,
        current: Option<&Arc<CoveredShadowCasters>>,
        mut remove: impl FnMut(MainEntity),
        mut restore: impl FnMut(MainEntity, Entity),
    ) {
        if let Some(current) = current {
            if self
                .previous
                .get(&view)
                .is_some_and(|old| Arc::ptr_eq(old, current))
            {
                return;
            }
            if !self.previous.contains_key(&view) {
                self.seen.push(view);
            }
            let previous = self.previous.insert(view, current.clone());
            for (&main, &render) in current.iter() {
                if previous.as_ref().and_then(|old| old.get(&main)) != Some(&render) {
                    remove(main);
                }
            }
            if let Some(previous) = previous {
                for (&main, &render) in previous.iter() {
                    if current.get(&main) != Some(&render) {
                        restore(main, render);
                    }
                }
            }
        } else if let Some(previous) = self.previous.remove(&view) {
            for (&main, &render) in previous.iter() {
                restore(main, render);
            }
        }
    }

    pub(super) fn finish(&mut self) {
        self.previous.retain(|view, _| self.seen.contains(view));
        self.seen.clear();
    }
}

/// Regional coverage follows main-world entity generations. The current
/// render pair is resolved only when a group returns to stock.
#[derive(Resource, Default)]
pub struct RegionalShadowQueueCoverage {
    views: HashMap<RetainedViewEntity, RegionalQueueView>,
}

pub(super) enum RegionalWithdrawal<'a> {
    Member(MainEntity),
    All(&'a MainEntityHashMap<usize>),
}

#[derive(Default)]
struct RegionalQueueView {
    epoch: bool,
    rosters: HashMap<[u8; 32], RegionalRoster>,
    groups: MainEntityHashMap<usize>,
    replaced: Vec<Arc<[Entity]>>,
}

struct RegionalRoster {
    epoch: bool,
    members: Arc<[Entity]>,
}

impl RegionalShadowQueueCoverage {
    pub(super) fn has_coverage(&self, view: RetainedViewEntity) -> bool {
        self.views.contains_key(&view)
    }

    /// Borrow the existing stock exclusions only for the exact current rosters.
    /// Offer ordering can change without changing ownership.
    pub(super) fn matching_groups<'a>(
        &self,
        view: RetainedViewEntity,
        current: impl Iterator<Item = ([u8; 32], &'a Arc<[Entity]>)>,
    ) -> Option<&MainEntityHashMap<usize>> {
        let previous = self.views.get(&view)?;
        let mut matched = 0;
        for (fingerprint, members) in current.filter(|(_, members)| !members.is_empty()) {
            let old = previous.rosters.get(&fingerprint)?;
            if !Arc::ptr_eq(&old.members, members) {
                return None;
            }
            matched += 1;
        }
        (matched == previous.rosters.len()).then_some(&previous.groups)
    }

    pub(super) fn update<'a>(
        &mut self,
        view: RetainedViewEntity,
        current: impl Iterator<Item = ([u8; 32], &'a Arc<[Entity]>)>,
        initial_groups: Option<MainEntityHashMap<usize>>,
        mut remove: impl FnMut(MainEntity),
        mut restore: impl FnMut(RegionalWithdrawal<'_>),
    ) -> (Option<&MainEntityHashMap<usize>>, usize) {
        let mut current = current.filter(|(_, members)| !members.is_empty()).peekable();
        if current.peek().is_none() {
            let mut changed = 0;
            if let Some(old) = self.views.remove(&view) {
                changed = old.rosters.len();
                restore(RegionalWithdrawal::All(&old.groups));
            }
            return (None, changed);
        }

        let state = self.views.entry(view).or_default();
        if state.rosters.is_empty() && let Some(groups) = initial_groups {
            // Queue accepted the very same plan whose rosters built this map.
            let epoch = state.epoch;
            state.rosters.extend(current.map(|(fingerprint, members)| {
                (fingerprint, RegionalRoster { epoch, members: members.clone() })
            }));
            groups.keys().copied().for_each(&mut remove);
            state.groups = groups;
            return (Some(&state.groups), state.rosters.len());
        }
        state.epoch = !state.epoch;
        let epoch = state.epoch;
        let mut changed = 0;
        // Install new memberships before withdrawing old ones. A group that
        // changes region owners remains suppressed in the same stock phase.
        for (fingerprint, members) in current {
            if let Some(old) = state.rosters.get_mut(&fingerprint) {
                old.epoch = epoch;
                if Arc::ptr_eq(&old.members, members) {
                    continue;
                }
                state.replaced.push(core::mem::replace(&mut old.members, members.clone()));
            } else {
                state.rosters.insert(fingerprint, RegionalRoster {
                    epoch,
                    members: members.clone(),
                });
            }
            changed += 1;
            for &source in members.iter() {
                let main = MainEntity::from(source);
                let count = state.groups.entry(main).or_default();
                if *count == 0 {
                    remove(main);
                }
                *count += 1;
            }
        }

        let mut retire = |members: &[Entity]| {
            for &source in members {
                let main = MainEntity::from(source);
                let count = state.groups.get_mut(&main).expect("a retired region owns its groups");
                *count -= 1;
                if *count == 0 {
                    state.groups.remove(&main);
                    restore(RegionalWithdrawal::Member(main));
                }
            }
        };
        state.rosters.retain(|_, roster| {
            if roster.epoch == epoch {
                return true;
            }
            changed += 1;
            retire(&roster.members);
            false
        });
        for members in state.replaced.drain(..) {
            retire(&members);
        }
        (Some(&state.groups), changed)
    }

    pub(super) fn retain(&mut self, mut keep: impl FnMut(RetainedViewEntity) -> bool) {
        self.views.retain(|view, _| keep(*view));
    }
}

pub(super) fn covered(
    coverage: Option<&CoveredShadowCasters>,
    main: MainEntity,
    render: Entity,
) -> bool {
    coverage.and_then(|cover| cover.get(&main)) == Some(&render)
}

pub(super) fn begin_queue(plans: &mut StaticShadowPlans, frame: u32) {
    if plans.committed_frame != Some(frame) {
        plans.queued = plans.pending.take().filter(|plans| plans.frame == frame);
        plans.committed_frame = Some(frame);
    }
}

/// Whether QueueMeshes already committed this view to static depth plus its residual.
pub fn static_shadow_depth_queued(world: &World, view: &ShadowOverlayView) -> bool {
    queued_static_shadow_depth(world, view).is_some()
}

/// Borrow the exact seed and generation already committed by QueueMeshes for this view.
pub fn queued_static_shadow_depth<'w>(
    world: &'w World,
    view: &ShadowOverlayView,
) -> Option<(&'w StaticShadowSeed, StaticShadowDepthGeneration)> {
    queued_seed(world.get_resource::<StaticShadowPlans>(), view.view, view.frame)
        .filter(|(seed, _)| &seed.view == view)
}

pub(super) fn queued_seed(
    plans: Option<&StaticShadowPlans>,
    view: Entity,
    frame: u32,
) -> Option<(&StaticShadowSeed, StaticShadowDepthGeneration)> {
    let queued = plans?
        .queued
        .as_ref()
        .filter(|plans| plans.frame == frame)?;
    let (seed, generation) = queued.views.get(&view)?;
    Some((seed, *generation))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_shadow_queue_never_reuses_a_previous_frame_offer() {
        let mut plans = StaticShadowPlans::default();
        let offer = |frame| PlanSet {
            frame,
            views: HashMap::new(),
        };
        plans.pending = Some(offer(8));
        begin_queue(&mut plans, 9);
        assert!(plans.pending.is_none() && plans.queued.is_none());
        plans.pending = Some(offer(9));
        begin_queue(&mut plans, 10);
        assert!(plans.queued.is_none());
        plans.pending = Some(offer(11));
        begin_queue(&mut plans, 11);
        assert_eq!(plans.queued.as_ref().unwrap().frame, 11);
        begin_queue(&mut plans, 11);
        assert_eq!(plans.queued.as_ref().unwrap().frame, 11);
        begin_queue(&mut plans, 12);
        assert!(plans.queued.is_none());
    }

    #[test]
    fn conflicting_c2_offers_keep_the_independent_c3_generation() {
        let mut world = World::new();
        let c2 = world.spawn_empty().id();
        let c3 = world.spawn_empty().id();
        let generation = |revision| StaticShadowDepthGeneration {
            revision: NonZeroU64::new(revision).unwrap(),
            atlas: TextureId::new(),
            rays: [0; 3],
        };
        let c3_generation = generation(3);
        let views = collect_view_offers(
            [
                (c2, generation(1)),
                (c3, c3_generation),
                (c2, generation(2)),
            ]
            .into_iter(),
        );
        assert_eq!(views.len(), 1);
        assert_eq!(views.get(&c3), Some(&c3_generation));
        assert!(!views.contains_key(&c2));
    }

    #[test]
    fn static_shadow_queue_restores_unchanged_entities_and_separates_views() {
        let mut world = World::new();
        let main = MainEntity::from(world.spawn_empty().id());
        let render = world.spawn_empty().id();
        let other = world.spawn_empty().id();
        let owner = MainEntity::from(world.spawn_empty().id());
        let eye = RetainedViewEntity::new(owner, Some(main), 3);
        let mirror = RetainedViewEntity::new(owner, Some(other.into()), 3);
        let first = Arc::new(CoveredShadowCasters::from_iter([(main, render)]));
        let next = Arc::new(CoveredShadowCasters::from_iter([(main, other)]));
        let mut state = ShadowQueueCoverage::default();
        let mut removed = Vec::new();
        let mut restored = Vec::new();
        let mut update = |view, cover| {
            state.update(
                view,
                cover,
                |entity| removed.push(entity),
                |main, render| restored.push((main, render)),
            );
        };
        update(eye, Some(&first));
        update(mirror, Some(&first));
        update(eye, Some(&first));
        update(mirror, None);
        update(eye, Some(&next));
        update(eye, None);
        assert_eq!(removed, [main, main, main]);
        assert_eq!(restored, [(main, render), (main, render), (main, other)]);
        assert!(covered(Some(&first), main, render));
        assert!(!covered(Some(&next), main, render));
        assert!(!covered(None, main, render));
    }

    #[test]
    fn regional_overlap_reuses_only_exact_rosters_in_any_offer_order() {
        let mut world = World::new();
        let owner = MainEntity::from(world.spawn_empty().id());
        let eye = MainEntity::from(world.spawn_empty().id());
        let view = RetainedViewEntity::new(owner, Some(eye), 3);
        let [a, b, c] = core::array::from_fn(|_| world.spawn_empty().id());
        let west: Arc<[_]> = [a].into();
        let east: Arc<[_]> = [b].into();
        let replaced: Arc<[_]> = [c].into();
        let empty: Arc<[_]> = [].into();
        let west_claim = ([1; 32], &west);
        let east_claim = ([2; 32], &east);
        let mut coverage = RegionalShadowQueueCoverage::default();
        coverage.update(view, [west_claim, east_claim].into_iter(), None, |_| {}, |_| {});

        let groups = coverage.matching_groups(
            view,
            [east_claim, ([3; 32], &empty), west_claim].into_iter(),
        ).unwrap();
        assert!(groups.contains_key(&MainEntity::from(a)));
        assert!(groups.contains_key(&MainEntity::from(b)));
        assert!(!groups.contains_key(&MainEntity::from(c)));
        for rosters in [[west_claim, ([2; 32], &replaced)], [west_claim, ([2; 32], &empty)]] {
            assert!(coverage.matching_groups(view, rosters.into_iter()).is_none());
        }
    }

    #[test]
    fn regional_queue_updates_changed_rosters_and_keeps_groups_across_owner_changes() {
        let mut world = World::new();
        let owner = MainEntity::from(world.spawn_empty().id());
        let camera = MainEntity::from(world.spawn_empty().id());
        let view = RetainedViewEntity::new(owner, Some(camera), 3);
        let [a, b, c, d] = core::array::from_fn(|_| world.spawn_empty().id());
        let west: Arc<[_]> = [a, b].into();
        let east: Arc<[_]> = [b, c].into();
        let parent: Arc<[_]> = [a, b, c, d].into();
        let trimmed: Arc<[_]> = [b, d].into();
        let west_claim = ([1; 32], &west);
        let east_claim = ([2; 32], &east);
        let parent_claim = ([3; 32], &parent);
        let mut state = RegionalShadowQueueCoverage::default();
        let mut check = |rosters: &[([u8; 32], &Arc<[Entity]>)],
                         initial_groups, changed, current, covered: &[Entity], restored: &[Entity]| {
            let mut newly_covered = Vec::new();
            let mut withdrawn = Vec::new();
            let (groups, delta) = state.update(
                view,
                rosters.iter().copied(),
                initial_groups,
                |main| newly_covered.push(main.id()),
                |change| match change {
                    RegionalWithdrawal::Member(main) => withdrawn.push(main.id()),
                    RegionalWithdrawal::All(groups) => {
                        withdrawn.extend(groups.keys().map(|main| main.id()));
                    }
                },
            );
            assert_eq!(delta, changed);
            assert_eq!(groups.map_or(0, |groups| groups.len()), current);
            let mut expected_covered = covered.to_vec();
            let mut expected_restored = restored.to_vec();
            newly_covered.sort_unstable();
            withdrawn.sort_unstable();
            expected_covered.sort_unstable();
            expected_restored.sort_unstable();
            assert_eq!(newly_covered, expected_covered);
            assert_eq!(withdrawn, expected_restored);
        };

        let initial = [(a, 1), (b, 2), (c, 1)].into_iter()
            .map(|(owner, count)| (MainEntity::from(owner), count)).collect();
        check(&[west_claim, east_claim], Some(initial), 2, 3, &[a, b, c], &[]);
        check(&[east_claim, west_claim], None, 0, 3, &[], &[]);
        check(&[parent_claim], None, 3, 4, &[d], &[]);
        check(&[([3; 32], &trimmed)], None, 1, 2, &[], &[a, c]);
        check(&[], None, 1, 0, &[], &[b, d]);
        check(&[], None, 0, 0, &[], &[]);
    }
}
