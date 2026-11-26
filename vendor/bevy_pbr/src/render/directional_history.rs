//! Completion of physical stock directional layer writes. Content revisions and
//! receiver coverage are separate prerequisites for sampling a previous frame.
use alloc::sync::Arc;
use bevy_app::SubApp;
use bevy_asset::AssetId;
use bevy_camera::{primitives::Frustum, visibility::RenderLayers};
use bevy_diagnostic::FrameCount;
use bevy_ecs::prelude::{Component, Resource};
use bevy_ecs::prelude::{IntoScheduleConfigs, Res, ResMut};
use bevy_light::shadow_spatial::ProjectedShadowReceivers;
use bevy_math::Vec3;
use bevy_mesh::Mesh;
use bevy_platform::time::Instant;
use bevy_render::{
    render_resource::TextureId,
    renderer::{
        PendingCommandBuffers, PendingSubmitBoundary, RenderGraph, RenderGraphSystems, RenderQueue,
    },
    sync_world::{MainEntity, MainEntityHashMap},
};
use core::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use crate::{ShadowOverlayView, render::mesh::AuthoredOpaqueShadowFamily};

pub(super) type OpaqueCasterWrites = MainEntityHashMap<AuthoredOpaqueShadowFamily>;

/// Receiver parameters copied from the light and cascade uniforms for this write.
#[derive(Clone, Component, Debug)]
pub struct DirectionalDepthSampling {
    pub texel_size: f32,
    pub dir_to_light: Vec3,
    pub guarded: bool,
    pub caster_receiver_region: Option<Arc<ProjectedShadowReceivers>>,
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
    pub caster_frustum: Frustum,
    pub content_revision: Option<u64>,
    pub spatial_caster_validation: bool,
    pub(super) opaque_casters: Option<Arc<OpaqueCasterWrites>>,
    pub recorded_at: Instant,
}

impl DirectionalDepthWrite {
    pub(super) fn wrote_opaque_family(
        &self,
        entity: MainEntity,
        old: AssetId<Mesh>,
        new: AssetId<Mesh>,
    ) -> bool {
        self.opaque_casters
            .as_ref()
            .and_then(|casters| casters.get(&entity))
            .is_some_and(|family| {
                family.iter().any(|tier| tier.mesh == Some(old))
                    && family.iter().any(|tier| tier.mesh == Some(new))
            })
    }
}

struct Slot {
    write: DirectionalDepthWrite,
    complete: Arc<AtomicBool>,
    encoded: bool,
    queue: Option<u64>,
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
    pub(super) fn install(render: &mut SubApp) {
        render
            .init_resource::<Self>()
            .init_resource::<SubmitProof>()
            .add_systems(
                RenderGraph,
                (
                    begin_graph.in_set(RenderGraphSystems::Begin),
                    before_submit
                        .after(RenderGraphSystems::Render)
                        .before(RenderGraphSystems::Submit),
                    after_submit
                        .after(RenderGraphSystems::Submit)
                        .before(RenderGraphSystems::Finish),
                ),
            );
    }

    pub fn completed(&self, texture: TextureId, layer: u32) -> Option<DirectionalDepthWrite> {
        let bank = self.0.lock().unwrap();
        let allocation = bank.as_ref().filter(|a| a.texture == texture)?;
        let slot = allocation.layers.get(layer as usize)?.as_ref()?;
        slot.complete
            .load(Ordering::Acquire)
            .then(|| slot.write.clone())
    }

    /// A validated writer on the same queue can be sampled by a later
    /// submission while it is in flight. No GPU fence is needed for ordering.
    pub(super) fn submitted(
        &self,
        texture: TextureId,
        layer: u32,
        queue: u64,
    ) -> Option<DirectionalDepthWrite> {
        let history = self.0.lock().unwrap();
        let allocation = history.as_ref().filter(|a| a.texture == texture)?;
        let slot = allocation.layers.get(layer as usize)?.as_ref()?;
        (slot.queue == Some(queue)).then(|| slot.write.clone())
    }

    pub(super) fn encoded(
        &self,
        texture: TextureId,
        layer: u32,
        ticket: &Arc<AtomicBool>,
        spatial_caster_validation: bool,
        opaque_casters: Option<Arc<OpaqueCasterWrites>>,
    ) {
        let mut history = self.0.lock().unwrap();
        if let Some(slot) = history
            .as_mut()
            .filter(|a| a.texture == texture)
            .and_then(|a| a.layers.get_mut(layer as usize))
            .and_then(Option::as_mut)
            && Arc::ptr_eq(&slot.complete, ticket)
        {
            slot.encoded = true;
            slot.write.spatial_caster_validation = spatial_caster_validation;
            slot.write.opaque_casters = opaque_casters;
        }
    }

    fn confirm_submitted(&self, frame: u32, queue: u64) {
        if let Some(active) = self.0.lock().unwrap().as_mut() {
            for slot in active.layers.iter_mut().flatten() {
                if slot.encoded && slot.write.producer.frame == frame {
                    slot.queue = Some(queue);
                }
            }
        }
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
            encoded: false,
            queue: None,
        });
        Some(complete)
    }
}

#[derive(Resource, Default)]
struct SubmitProof {
    start: Option<PendingSubmitBoundary>,
    before: Option<PendingSubmitBoundary>,
}

fn begin_graph(
    mut queue: ResMut<RenderQueue>,
    mut pending: ResMut<PendingCommandBuffers>,
    mut proof: ResMut<SubmitProof>,
) {
    proof.start = Some(PendingSubmitBoundary::observe(&mut queue, &mut pending));
    proof.before = None;
}

fn before_submit(
    queue: Res<RenderQueue>,
    pending: Res<PendingCommandBuffers>,
    mut proof: ResMut<SubmitProof>,
) {
    proof.before = PendingSubmitBoundary::snapshot(&queue, &pending);
}

fn after_submit(
    queue: Res<RenderQueue>,
    pending: Res<PendingCommandBuffers>,
    proof: Res<SubmitProof>,
    history: Res<DirectionalDepthHistory>,
    frame: Res<FrameCount>,
) {
    let Ok(submission) = PendingSubmitBoundary::submitted_batch(
        proof.start,
        proof.before,
        PendingSubmitBoundary::snapshot(&queue, &pending),
    ) else {
        return;
    };
    history.confirm_submitted(frame.0, submission.queue_id);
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
                caster_receiver_region: None,
            },
            shared_with: None,
            light_layers: RenderLayers::default(),
            caster_frustum: Frustum(bevy_shape::ViewFrustum::from_clip_from_world(
                &bevy_math::Mat4::IDENTITY,
            )),
            content_revision: Some(1),
            spatial_caster_validation: false,
            opaque_casters: None,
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
        history.encoded(texture, 3, &first, true, None);
        history.confirm_submitted(5, 4);
        assert!(history.submitted(texture, 3, 4).is_none());
        history.encoded(texture, 3, &second, true, None);
        history.confirm_submitted(6, 4);
        assert!(history.submitted(texture, 3, 4).is_none());
        history.confirm_submitted(5, 4);
        assert!(
            history
                .submitted(texture, 3, 4)
                .unwrap()
                .spatial_caster_validation
        );
        assert!(history.submitted(texture, 3, 5).is_none());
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
