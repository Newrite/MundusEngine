use core::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use bevy_ecs::prelude::*;
use bevy_render::render_resource::TextureId;

/// Enables the optional visibility weight in this world's PBR pipelines.
#[derive(Resource)]
pub struct SpotShadowFades;

/// A visibility weight and completion ticket for one admission of one spot.
/// A new admission starts at zero and gets a new ticket.
#[derive(Clone, Component, Default)]
pub struct SpotShadowFade {
    visibility: u8,
    write: Arc<AtomicU64>,
}

impl SpotShadowFade {
    pub fn set_visibility(&mut self, visibility: u8) -> bool {
        let changed = self.visibility != visibility;
        self.visibility = visibility;
        changed
    }

    /// The physical target revision whose first shadow write finished.
    pub fn completed_revision(&self) -> Option<u64> {
        let bits = self.write.load(Ordering::Acquire);
        (bits & 3 == COMPLETE).then_some(bits & !3)
    }
}

const PENDING: u64 = 0;
const QUEUED: u64 = 1;
const COMPLETE: u64 = 2;

// The high byte stores 255 minus the visibility weight. Zero encodes stock full
// visibility without a new field in the clustered light buffer.
pub(super) const VISIBILITY_SHIFT: u32 = 24;

/// Identifies the exact physical slice current for a retained stock shadow view.
#[derive(Clone, Component)]
pub struct SpotShadowTarget {
    texture: TextureId,
    layer: u32,
    light: Entity,
    fade: SpotShadowFade,
    revision: u64,
}

impl SpotShadowTarget {
    pub(super) fn new(
        texture: TextureId,
        layer: u32,
        light: Entity,
        fade: &SpotShadowFade,
    ) -> Self {
        // An earlier callback can race with reallocation. It can only complete
        // its own revision; this single render-world writer advances the stamp.
        let revision = (fade.write.load(Ordering::Relaxed) & !3).wrapping_add(4);
        fade.write.store(revision | PENDING, Ordering::Release);
        Self {
            texture,
            layer,
            light,
            fade: fade.clone(),
            revision,
        }
    }

    pub(super) fn matches(
        &self,
        texture: TextureId,
        layer: u32,
        light: Entity,
        fade: &SpotShadowFade,
    ) -> bool {
        self.texture == texture
            && self.layer == layer
            && self.light == light
            && Arc::ptr_eq(&self.fade.write, &fade.write)
    }

    pub(super) fn visibility_flags(&self, fade: &SpotShadowFade) -> Option<u32> {
        (fade.completed_revision() == Some(self.revision))
            .then_some(u32::from(u8::MAX - fade.visibility) << VISIBILITY_SHIFT)
    }

    /// A successful recording can register at most one completion for this revision.
    pub(super) fn claim(&self) -> Option<impl FnOnce() + use<>> {
        let pending = self.revision | PENDING;
        let queued = self.revision | QUEUED;
        let complete = self.revision | COMPLETE;
        self.fade
            .write
            .compare_exchange(pending, queued, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        let write = Arc::clone(&self.fade.write);
        Some(move || {
            let _ = write.compare_exchange(queued, complete, Ordering::Release, Ordering::Relaxed);
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previous_write_cannot_unlock_replaced_slice_or_readmitted_light() {
        let light = Entity::from_raw_u32(10).unwrap();
        let old = TextureId::new();
        let new = TextureId::new();
        let mut fade = SpotShadowFade::default();
        fade.set_visibility(100);
        let original = SpotShadowTarget::new(old, 2, light, &fade);
        let original_callback = original.claim().unwrap();
        assert!(original.claim().is_none());
        assert!(original.visibility_flags(&fade).is_none());

        let replacement = SpotShadowTarget::new(new, 4, light, &fade);
        assert!(!original.matches(new, 4, light, &fade));
        original_callback();
        assert!(fade.completed_revision().is_none());
        assert!(replacement.visibility_flags(&fade).is_none());
        replacement.claim().unwrap()();
        assert_eq!(
            replacement.visibility_flags(&fade),
            Some(155 << VISIBILITY_SHIFT)
        );

        let readmitted = SpotShadowFade::default();
        assert!(!replacement.matches(new, 4, light, &readmitted));
        assert!(readmitted.completed_revision().is_none());
    }
}
