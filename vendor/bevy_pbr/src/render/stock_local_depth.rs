//! Completed content in an exclusively bound stock point face or spot slice.
mod footprint;
pub(crate) mod mixed;

use super::spot_shadow_fade::SpotShadowTarget;
use crate::opaque_snapshot::{PlanarShadowFootprints, planar_shadow_bounds::Footprint};
use crate::{CompactShadowGeometry, PreparedLocalShadowGeometry};
use alloc::sync::Arc;
use bevy_camera::visibility::RenderLayers;
use bevy_diagnostic::FrameCount;
use bevy_ecs::prelude::*;
use bevy_platform::sync::Mutex;
use bevy_render::{
    mesh::allocator::MeshAllocator,
    render_phase::{DrawCommandCensus, PreparedDrawOutcomes},
    render_resource::TextureId,
    sync_world::MainEntity,
    view::{ExtractedView, RetainedViewEntity},
};
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Incremental comparison during the existing local geometry selection walk. Stable frames
/// keep their token and their roster allocations. A change of traversal order is a safe miss.
#[derive(Default)]
pub(crate) struct LayerInputs {
    pub(crate) frame: u32,
    expected: Option<usize>,
    mixed: bool,
    triangles: u64,
    visited: usize,
    members: usize,
    changed: bool,
    sealed: bool,
    roster: Vec<(MainEntity, PreparedLocalShadowGeometry)>,
    revision: Arc<()>,
    issued: AtomicUsize,
}

impl LayerInputs {
    pub(crate) fn begin(&mut self, frame: u32, expected: Option<usize>) {
        self.frame = frame;
        self.expected = expected;
        self.mixed = false;
        self.triangles = 0;
        self.visited = 0;
        self.members = 0;
        self.changed = false;
        self.sealed = false;
        *self.issued.get_mut() = 0;
    }

    pub(crate) fn allow_mixed(&mut self) {
        self.mixed = true;
    }

    pub(crate) fn mixed(&self) -> bool {
        self.mixed
            && self.sealed
            && self.members > 0
            && self.visited == self.members
            && !self.complete()
    }

    pub(crate) fn visit(&mut self) {
        self.visited += 1;
    }
    pub(crate) fn reject(&mut self) {
        self.expected = None;
        self.mixed = false;
    }

    pub(crate) fn member(&mut self, entity: MainEntity, choice: &PreparedLocalShadowGeometry) {
        if self.mixed {
            self.triangles = self.triangles.saturating_add(choice.triangles());
        }
        let index = self.members;
        self.members += 1;
        if let Some((previous, old)) = self.roster.get_mut(index) {
            if *previous == entity && old.same_depth(choice) {
                return;
            }
            *previous = entity;
            *old = choice.clone();
        } else {
            self.roster.push((entity, choice.clone()));
        }
        self.changed = true;
    }

    pub(crate) fn finish(&mut self) {
        self.sealed = true;
        if self.changed || self.members != self.roster.len() {
            self.revision = Arc::new(());
            self.roster.truncate(self.members);
        }
    }

    pub(crate) fn complete(&self) -> bool {
        self.sealed && self.expected == Some(self.members) && self.visited == self.members
    }

    pub(crate) fn issued(&self) {
        self.issued.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Clone, PartialEq)]
struct Projection {
    retained: RetainedViewEntity,
    world_from_view: [u32; 16],
    clip_from_view: [u32; 16],
    viewport: [u32; 4],
    layers: RenderLayers,
}

struct Cached {
    first_frame: u32,
    projection: Projection,
    members: Arc<()>,
    // Zero is unsubmitted. The callback publishes the producing frame plus one.
    producer: Arc<AtomicU64>,
}

#[derive(Default)]
struct History {
    cached: Option<Cached>,
    receipt: Option<LocalShadowLayerReceipt>,
    mixed_write: Option<MixedWrite>,
}

/// Previous successful writer of this physical layer, ordered on the render queue.
#[derive(Clone, Copy)]
pub(super) struct MixedWrite {
    frame: u32,
    seed: TextureId,
    residual: [u32; 4],
}

/// What the renderer did with this physical layer for this render frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalShadowLayerAction {
    Raster,
    Retained,
}

/// A retained action reuses a completed producer in precisely this texture/layer.
#[derive(Clone, Copy, Debug)]
pub struct LocalShadowLayerReceipt {
    pub frame: u32,
    pub texture: TextureId,
    pub layer: u32,
    pub action: LocalShadowLayerAction,
    pub producer_frame: Option<u32>,
    /// First cold recording for this incarnation, including equivalent writes still in flight.
    pub content_frame: Option<u32>,
    /// Certified model groups in the completed layer, when its entire phase was proved.
    pub static_groups: Option<usize>,
}

/// Content lifetime follows one physical local view binding. Rebinding replaces this component.
#[derive(Component)]
pub struct StockLocalDepth {
    texture: TextureId,
    layer: u32,
    history: Mutex<History>,
    fresh: core::sync::atomic::AtomicBool,
}

impl StockLocalDepth {
    pub(super) fn new(texture: TextureId, layer: u32) -> Self {
        Self {
            texture,
            layer,
            history: Mutex::new(History::default()),
            fresh: Default::default(),
        }
    }

    pub fn receipt(&self, frame: u32) -> Option<LocalShadowLayerReceipt> {
        self.history
            .lock()
            .unwrap()
            .receipt
            .filter(|r| r.frame == frame)
    }

    pub(super) fn plan<'a>(
        &self,
        world: &'a World,
        entity: Entity,
        view: &ExtractedView,
        occlusion: bool,
    ) -> Option<Plan<'a>> {
        let frame = world.resource::<FrameCount>().0;
        let current = world
            .get_resource::<CompactShadowGeometry>()
            .and_then(|owner| owner.local_layer(frame, entity))
            .and_then(|inputs| {
                Self::projection(world, entity, view, occlusion)
                    .map(|projection| (projection, inputs))
            });
        let Some((projection, inputs)) = current else {
            self.withdraw();
            return None;
        };
        Some(self.select(frame, projection, inputs))
    }

    fn projection(
        world: &World,
        entity: Entity,
        view: &ExtractedView,
        occlusion: bool,
    ) -> Option<Projection> {
        if world
            .get_resource::<PlanarShadowFootprints>()
            .is_some_and(|regions| !matches!(regions.get(entity), Footprint::Full))
            || occlusion
            || view.invert_culling
            || view.clip_from_world.is_some()
            || world
                .get::<SpotShadowTarget>(entity)
                .is_some_and(|target| target.awaiting_write())
            || view.viewport.x != 0
            || view.viewport.y != 0
            || view.viewport.z == 0
            || view.viewport.w == 0
        {
            return None;
        }
        let world_from_view = view.world_from_view.to_matrix();
        if !world_from_view.is_finite() || !view.clip_from_view.is_finite() {
            return None;
        }
        // Each full caster carries its own upload and each compact caster its product certificate.
        // The allocator's external-write opt-out still applies to this exact-depth proof.
        world
            .get_resource::<MeshAllocator>()?
            .content_generation()?;
        let projection = Projection {
            retained: view.retained_view_entity,
            world_from_view: world_from_view.to_cols_array().map(f32::to_bits),
            clip_from_view: view.clip_from_view.to_cols_array().map(f32::to_bits),
            viewport: view.viewport.to_array(),
            layers: world.get::<RenderLayers>(entity)?.clone(),
        };
        Some(projection)
    }

    fn select<'a>(&self, frame: u32, projection: Projection, inputs: &'a LayerInputs) -> Plan<'a> {
        let mut history = self.history.lock().unwrap();
        history.receipt = None;
        let changed = history.cached.as_ref().is_none_or(|cached| {
            cached.projection != projection || !Arc::ptr_eq(&cached.members, &inputs.revision)
        });
        if changed {
            history.cached = Some(Cached {
                first_frame: frame,
                projection,
                members: inputs.revision.clone(),
                producer: Arc::default(),
            });
        }
        let producer = history.cached.as_ref().unwrap().producer.clone();
        let completed = producer
            .load(Ordering::Acquire)
            .checked_sub(1)
            .map(|n| n as u32);
        if let Some(origin) = completed {
            history.receipt = Some(LocalShadowLayerReceipt {
                frame,
                texture: self.texture,
                layer: self.layer,
                action: LocalShadowLayerAction::Retained,
                producer_frame: Some(origin),
                content_frame: history.cached.as_ref().map(|cached| cached.first_frame),
                static_groups: Some(inputs.members),
            });
        }
        Plan {
            frame,
            inputs,
            producer,
            hit: completed.is_some(),
        }
    }

    pub(super) fn withdraw(&self) {
        *self.history.lock().unwrap() = History::default();
    }

    /// Request physical commands when a diagnostic needs to observe a fresh producer.
    pub fn request_raster(&self) {
        self.fresh.store(true, Ordering::Release);
        self.withdraw();
    }

    pub(super) fn take_raster_request(&self) -> bool {
        self.fresh.swap(false, Ordering::AcqRel)
    }

    pub(super) fn take_mixed_write(&self) -> Option<MixedWrite> {
        self.history.lock().unwrap().mixed_write.take()
    }

    pub(super) fn raster(
        &self,
        frame: u32,
        static_groups: Option<usize>,
        mixed_write: Option<MixedWrite>,
    ) {
        let mut history = self.history.lock().unwrap();
        if static_groups.is_none() {
            history.cached = None;
        }
        history.mixed_write = mixed_write;
        history.receipt = Some(LocalShadowLayerReceipt {
            frame,
            texture: self.texture,
            layer: self.layer,
            action: LocalShadowLayerAction::Raster,
            producer_frame: None,
            content_frame: history.cached.as_ref().map(|cached| cached.first_frame),
            static_groups,
        });
    }
}

pub(super) struct Plan<'a> {
    frame: u32,
    inputs: &'a LayerInputs,
    producer: Arc<AtomicU64>,
    pub(super) hit: bool,
}

impl Plan<'_> {
    pub(super) fn members(&self) -> usize {
        self.inputs.members
    }

    pub(super) fn completion(
        &self,
        items: &PreparedDrawOutcomes,
        commands: &DrawCommandCensus,
    ) -> Option<impl FnOnce() + use<>> {
        let expected = self.inputs.members as u64;
        if items.issued_success != expected
            || commands.draws != expected
            || commands.direct_draws != expected
            || !recorded_all(items, commands)
            || self.inputs.issued.load(Ordering::Relaxed) as u64 != expected
        {
            return None;
        }
        let producer = self.producer.clone();
        let frame = u64::from(self.frame) + 1;
        Some(move || {
            let _ = producer.compare_exchange(0, frame, Ordering::Release, Ordering::Relaxed);
        })
    }
}

pub(super) fn recorded_all(items: &PreparedDrawOutcomes, commands: &DrawCommandCensus) -> bool {
    commands.raw_accesses == 0
        && items.skipped == 0
        && items.skipped_after_draw == 0
        && items.failed == 0
        && items.untracked == 0
        && items.missing == 0
        && items.unreported == 0
        && items.success_without_draw == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stock_local_requires_complete_membership_and_a_sealed_selection() {
        let mut inputs = LayerInputs::default();
        inputs.begin(1, Some(0));
        assert!(!inputs.complete());
        inputs.finish();
        assert!(inputs.complete());
        inputs.begin(2, Some(1));
        inputs.visit();
        inputs.finish();
        assert!(
            !inputs.complete(),
            "pending geometry cannot make the visible member disappear"
        );
        inputs.begin(3, Some(0));
        inputs.reject();
        inputs.finish();
        assert!(
            !inputs.complete(),
            "ordinary or custom draws disallow reuse"
        );
    }

    #[test]
    fn stock_local_only_reuses_completed_draws_in_the_same_projection_and_binding() {
        let mut world = World::new();
        let view = world.spawn_empty().id();
        let projection = |offset| Projection {
            retained: RetainedViewEntity::new(view.into(), None, 0),
            world_from_view: [offset; 16],
            clip_from_view: [1; 16],
            viewport: [0, 0, 64, 64],
            layers: RenderLayers::default(),
        };
        let stock = StockLocalDepth::new(TextureId::new(), 5);
        let mut inputs = LayerInputs::default();
        inputs.begin(9, Some(1));
        inputs.members = 1;
        let mut commands = DrawCommandCensus::default();
        commands.draws = 1;
        commands.direct_draws = 1;
        let mut outcomes = PreparedDrawOutcomes {
            issued_success: 1,
            ..Default::default()
        };
        let plan = stock.select(9, projection(0), &inputs);
        assert!(!plan.hit && plan.completion(&outcomes, &commands).is_none());
        inputs.issued();
        outcomes.skipped = 1;
        assert!(plan.completion(&outcomes, &commands).is_none());
        outcomes.skipped = 0;
        let late = plan.completion(&outcomes, &commands).unwrap();
        assert!(!stock.select(10, projection(0), &inputs).hit);
        assert!(!stock.select(11, projection(1), &inputs).hit);
        late();
        assert!(!stock.select(12, projection(1), &inputs).hit);
        stock
            .select(12, projection(1), &inputs)
            .completion(&outcomes, &commands)
            .unwrap()();
        assert!(stock.select(13, projection(1), &inputs).hit);
        let receipt = stock.receipt(13).unwrap();
        assert_eq!(
            (receipt.producer_frame, receipt.layer, receipt.static_groups),
            (Some(12), 5, Some(1))
        );
        assert!(stock.receipt(12).is_none());
        let rebound = StockLocalDepth::new(stock.texture, 6);
        assert!(!rebound.select(14, projection(1), &inputs).hit);
        stock.raster(14, None, None);
        assert!(!stock.select(15, projection(1), &inputs).hit);
    }
}
