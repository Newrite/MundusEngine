//! Completion of physical stock directional layer writes. Content revisions and
//! receiver coverage are separate prerequisites for sampling a previous frame.
use alloc::sync::Arc;
use bevy_camera::visibility::RenderLayers;
use bevy_ecs::prelude::{Component, Resource};
use bevy_math::Vec3;
use bevy_platform::time::Instant;
use bevy_render::{render_resource::TextureId, sync_world::MainEntity};
use core::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use crate::ShadowOverlayView;

/// Receiver parameters copied from the light and cascade uniforms for this write.
#[derive(Clone, Copy, Component, Debug)]
pub struct DirectionalDepthSampling {
    pub texel_size: f32,
    pub dir_to_light: Vec3,
    pub guarded: bool,
}

/// A completed, full, direct C2/C3 raster. The producer identifies the retained
/// eye and light, physical layer, edge, clip matrix, biases and frame. Successful
/// encoding does not establish that the queue contained every required caster.
#[derive(Clone, Debug)]
pub struct DirectionalDepthWrite {
    pub producer: ShadowOverlayView,
    pub sampling: DirectionalDepthSampling,
    pub shared_with: Option<MainEntity>,
    pub light_layers: RenderLayers,
    pub content_revision: Option<u64>,
    pub recorded_at: Instant,
}

struct Slot {
    write: DirectionalDepthWrite,
    complete: Arc<AtomicBool>,
}

struct Allocation {
    texture: TextureId,
    edge: u32,
    layers: Vec<Option<Slot>>,
}

/// Install in the render world to track the resident stock directional prefix.
/// Looking up a layer returns only its latest GPU-completed full writer. A
/// pending, partial or failed overwrite immediately invalidates the previous one.
#[derive(Resource, Default)]
pub struct DirectionalDepthHistory(Mutex<Option<Allocation>>);

impl DirectionalDepthHistory {
    pub fn completed(&self, texture: TextureId, layer: u32) -> Option<DirectionalDepthWrite> {
        let bank = self.0.lock().unwrap();
        let allocation = bank.as_ref().filter(|a| a.texture == texture)?;
        let slot = allocation.layers.get(layer as usize)?.as_ref()?;
        slot.complete
            .load(Ordering::Acquire)
            .then(|| slot.write.clone())
    }

    pub(super) fn select(&self, target: Option<(TextureId, u32, usize)>) {
        let mut bank = self.0.lock().unwrap();
        let Some((texture, edge, layers)) = target.filter(|(_, _, layers)| *layers > 0) else {
            *bank = None;
            return;
        };
        if bank
            .as_ref()
            .is_none_or(|a| a.texture != texture || a.edge != edge)
        {
            *bank = Some(Allocation {
                texture,
                edge,
                layers: Vec::new(),
            });
        }
        // Spot shadows occupy the suffix following this directional prefix. A
        // layer handed to a spot cannot retain its old directional provenance.
        bank.as_mut().unwrap().layers.resize_with(layers, || None);
    }

    pub(crate) fn begin_write(
        &self,
        texture: TextureId,
        layer: u32,
        candidate: Option<DirectionalDepthWrite>,
    ) -> Option<Arc<AtomicBool>> {
        let mut bank = self.0.lock().unwrap();
        let allocation = bank.as_mut().filter(|a| a.texture == texture)?;
        let slot = allocation.layers.get_mut(layer as usize)?;
        *slot = None;
        let write = candidate.filter(|w| {
            w.producer.stock_texture == texture
                && w.producer.layer == layer
                && w.producer.size == [allocation.edge; 2]
        })?;
        // Each callback signals only its own write, even when the same retained
        // view overwrites this layer twice during one frame.
        let complete = Arc::new(AtomicBool::new(false));
        *slot = Some(Slot {
            write,
            complete: complete.clone(),
        });
        Some(complete)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy_ecs::entity::Entity;
    use bevy_render::view::RetainedViewEntity;

    #[test]
    fn overwritten_and_withdrawn_writes_cannot_publish() {
        let history = DirectionalDepthHistory::default();
        let texture = TextureId::new();
        let target = Some((texture, 64, 4));
        let entity = Entity::PLACEHOLDER;
        let write = DirectionalDepthWrite {
            producer: ShadowOverlayView {
                view: entity,
                retained: RetainedViewEntity::new(entity.into(), Some(entity.into()), 3),
                frame: 5,
                stock_texture: texture,
                layer: 3,
                light_index: 0,
                size: [64; 2],
                clip_from_world: bevy_math::Mat4::IDENTITY.to_cols_array().map(f32::to_bits),
                depth_bias: 0,
                normal_bias: 0,
            },
            sampling: DirectionalDepthSampling {
                texel_size: 1.0,
                dir_to_light: Vec3::Y,
                guarded: true,
            },
            shared_with: None,
            light_layers: RenderLayers::default(),
            content_revision: Some(1),
            recorded_at: Instant::now(),
        };
        history.select(target);
        let first = history
            .begin_write(texture, 3, Some(write.clone()))
            .unwrap();
        let second = history
            .begin_write(texture, 3, Some(write.clone()))
            .unwrap();
        first.store(true, Ordering::Release);
        assert!(history.completed(texture, 3).is_none());
        second.store(true, Ordering::Release);
        assert_eq!(
            history.completed(texture, 3).unwrap().producer,
            write.producer
        );
        history.begin_write(texture, 3, None);
        assert!(history.completed(texture, 3).is_none());
        let third = history.begin_write(texture, 3, Some(write)).unwrap();
        history.select(Some((texture, 64, 3)));
        history.select(target);
        third.store(true, Ordering::Release);
        assert!(history.completed(texture, 3).is_none());
    }
}
