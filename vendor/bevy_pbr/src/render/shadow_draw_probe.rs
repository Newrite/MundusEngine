use super::ShadowOverlayView;
use bevy_ecs::prelude::*;
use bevy_render::render_phase::{DrawCommandCensus, PreparedDrawOutcomes};
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
};

/// One-shot observation of an exact early direct C2/C3 pass. Install after view creation.
/// The receipt becomes available after submission completion, even if another view
/// has since overwritten the same stock attachment.
#[derive(Resource)]
pub struct ShadowLayerDrawProbe {
    target: ShadowOverlayView,
    claimed: AtomicBool,
    receipt: Arc<OnceLock<ShadowLayerDrawReceipt>>,
}

impl ShadowLayerDrawProbe {
    pub fn new(target: ShadowOverlayView) -> Self {
        Self {
            target,
            claimed: AtomicBool::new(false),
            receipt: Arc::default(),
        }
    }

    pub fn receipt(&self) -> Arc<OnceLock<ShadowLayerDrawReceipt>> {
        self.receipt.clone()
    }

    pub(crate) fn observes(&self, target: &ShadowOverlayView) -> bool {
        self.target == *target && !self.claimed.load(Ordering::Relaxed)
    }

    pub(super) fn claim(&self, world: &World, view: Entity) -> Option<ShadowOverlayView> {
        if view != self.target.view || self.claimed.load(Ordering::Relaxed) {
            return None;
        }
        let current = ShadowOverlayView::current(world, view)?;
        (current == self.target
            && self
                .claimed
                .compare_exchange(false, true, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok())
        .then_some(current)
    }
}

/// Historical command evidence. A successful direct draw may still generate zero fragments.
/// This does not establish cross-frame content identity or continued stock layer residency.
#[derive(Debug)]
pub struct ShadowLayerDrawReceipt {
    pub producer: ShadowOverlayView,
    /// Physical initial depth load operation recorded in the submitted pass.
    pub depth_load: bevy_render::render_resource::LoadOp<f32>,
    /// Physical raster rectangle, or None when the footprint suppressed phase draws.
    pub raster_rect: Option<[u32; 4]>,
    pub phase_ok: bool,
    pub items: PreparedDrawOutcomes,
    pub commands: DrawCommandCensus,
}
