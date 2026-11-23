//! Pre-queue ownership of a directional shadow attachment with complete static depth.

use crate::{
    ExtractedDirectionalLight, LightEntity, PlanarWaterCapture, PlanarWaterReceiver, Shadow,
    ShadowMaskBypass, ShadowOverlayView, SpecializedShadowMaterialPipelineCache, ViewLightEntities,
    ViewShadowBindings,
};
use bevy_diagnostic::FrameCount;
use bevy_ecs::prelude::*;
use bevy_math::Vec3;
use bevy_platform::collections::HashMap;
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

/// A ready seed for one exact direct C3 attachment. Its bind group must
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
        self.view.retained.subview_index == 3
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
                Some(LightEntity::Directional { light_entity, cascade_index: 3 })
                    if world.get::<ExtractedDirectionalLight>(*light_entity)
                        .is_some_and(|light| light.shadow_maps_enabled
                            && light.soft_shadow_size.unwrap_or_default() == 0.
                            && (light.transform.rotation() * Vec3::NEG_Z).to_array().map(f32::to_bits) == rays)
            )
    }

    pub(super) fn record<'pass>(&'pass self, pass: &mut TrackedRenderPass<'pass>) {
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
    generation: StaticShadowDepthGeneration,
    views: HashMap<Entity, StaticShadowSeed>,
}

/// Offer a complete source before QueueMeshes, normally from PrepareViews.
/// The primary and optional linked planar C3 consume the same completed
/// atlas generation. Finish buffer updates and approval before this call.
/// An absent or rejected offer queues stock coverage.
///
/// The producer owns mesh/material freshness, complete fallback for every
/// omitted caster, and content/texture generations until recording.
/// queue_shadows alone moves this request into the renderable plan, so a
/// newer request cannot alter the depth source of an already filtered phase.
pub fn offer_static_shadow_depth(
    world: &mut World,
    generation: StaticShadowDepthGeneration,
    primary_camera: Entity,
    primary: StaticShadowSeed,
    mirror: Option<(Entity, StaticShadowSeed)>,
) -> bool {
    if !withdraw_static_shadow_depth(world) {
        return false;
    }
    let frame = primary.view.frame;
    let valid_primary = primary.matches_view(world, primary_camera, generation.rays)
        && world.get::<PlanarWaterCapture>(primary_camera).is_none()
        && generation.atlas != primary.view.stock_texture;
    let valid_mirror = mirror.as_ref().is_none_or(|(camera, seed)| {
        let target = |camera| {
            world
                .get::<ExtractedCamera>(camera)
                .and_then(crate::opaque_snapshot::eye_target)
        };
        let link = world
            .get::<PlanarWaterReceiver>(primary_camera)
            .map(|receiver| receiver.0);
        let capture = world
            .get::<PlanarWaterCapture>(*camera)
            .map(|capture| capture.0);
        *camera != primary_camera
            && link.is_some_and(|link| {
                capture == Some(link)
                    && link.plane_height.is_finite()
                    && link.eye != link.mirror
                    && target(primary_camera) == Some(link.eye_target)
                    && target(*camera) == Some(crate::WaterEyeTarget::Image(link.mirror_target))
                    && primary.view.retained.auxiliary_entity.map(|eye| eye.id()) == Some(link.eye)
                    && seed.view.retained.auxiliary_entity.map(|eye| eye.id()) == Some(link.mirror)
            })
            && seed.view.retained.main_entity == primary.view.retained.main_entity
            && seed.view.frame == frame
            && seed.view.view != primary.view.view
            && generation.atlas != seed.view.stock_texture
            && seed.matches_view(world, *camera, generation.rays)
    });
    if !valid_primary || !valid_mirror {
        return false;
    }
    let mut plans = world.resource_mut::<StaticShadowPlans>();
    let mut views = HashMap::new();
    views.insert(primary.view.view, primary);
    if let Some((_, mirror)) = mirror {
        views.insert(mirror.view.view, mirror);
    }
    plans.pending = Some(PlanSet {
        frame,
        generation,
        views,
    });
    true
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
    queued_seed(
        world.get_resource::<StaticShadowPlans>(),
        view.view,
        view.frame,
    )
    .is_some_and(|(seed, _)| &seed.view == view)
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
    Some((queued.views.get(&view)?, queued.generation))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_shadow_queue_never_reuses_a_previous_frame_offer() {
        let mut plans = StaticShadowPlans::default();
        let generation = StaticShadowDepthGeneration {
            revision: NonZeroU64::MIN,
            atlas: TextureId::new(),
            rays: [0; 3],
        };
        let offer = |frame| PlanSet {
            frame,
            generation,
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
        assert_eq!(plans.queued.as_ref().unwrap().generation, generation);
        begin_queue(&mut plans, 11);
        assert_eq!(plans.queued.as_ref().unwrap().generation, generation);
        begin_queue(&mut plans, 12);
        assert!(plans.queued.is_none());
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
}
