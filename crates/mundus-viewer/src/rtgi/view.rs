use super::Owner;
use crate::render::{MainEye, PortalEye};
use bevy::{
    core_pipeline::core_3d::Opaque3d,
    light::IrradianceVolume,
    pbr::{MeshPipelineKey, RenderViewLightProbes, RetainLightProbeLayout, ViewKeyCache},
    prelude::*,
    render::{
        RenderApp,
        extract_resource::ExtractResource,
        render_phase::ViewBinnedRenderPhases,
        render_resource::{CachedPipelineState, PipelineCache},
        view::ExtractedView,
    },
};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

type ViewerCameras = Or<(With<MainEye>, With<PortalEye>)>;

pub(super) fn retain_layout(mut commands: Commands, cameras: Query<Entity, ViewerCameras>) {
    for e in &cameras {
        commands
            .entity(e)
            .insert(RetainLightProbeLayout::<IrradianceVolume>::default());
    }
}

#[derive(Resource, Default, Clone, ExtractResource)]
#[extract_app(RenderApp)]
pub(crate) struct Published {
    pub(super) volume: Option<Volume>,
    pub(super) expected: Option<u64>,
    rendered: Arc<AtomicU64>,
    rejected: Arc<AtomicU64>,
}

#[derive(Clone)]
pub(super) struct Volume {
    pub owner: Owner,
    pub generation: u64,
    pub atlas: AssetId<Image>,
    pub probe: Entity,
}

impl Published {
    pub(crate) fn capture_ready(&self) -> bool {
        self.expected
            .is_some_and(|id| id == self.rendered.load(Ordering::Acquire) && !self.rejected(id))
    }
    pub(super) fn rejected(&self, id: u64) -> bool {
        id <= self.rejected.load(Ordering::Acquire)
    }
    pub(super) fn reject(&self, id: u64) -> bool {
        self.rejected.fetch_max(id, Ordering::AcqRel) < id
    }
    pub(super) fn acknowledge(&self, generation: u64) {
        // Extraction and completed GPU readbacks can report different frames.
        self.rendered.fetch_max(generation, Ordering::Release);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct RasterReceipt {
    generation: u64,
    atlas_bound: bool,
    layout_active: bool,
    bins: usize,
    ready: usize,
}

// A completed ray dispatch alone cannot witness the raster consumer. Check the
// exact bound atlas, the main view's layout, and the pipelines of queued draws.
pub(super) fn observe(
    published: Res<Published>,
    views: Query<(
        &ExtractedView,
        Option<&RenderViewLightProbes<IrradianceVolume>>,
    )>,
    keys: Res<ViewKeyCache>,
    phases: Res<ViewBinnedRenderPhases<Opaque3d>>,
    cache: Res<PipelineCache>,
    mut last: Local<Option<RasterReceipt>>,
) {
    let Some(Volume {
        owner,
        generation: id,
        atlas,
        ..
    }) = &published.volume
    else {
        return;
    };
    if published.rejected(*id) {
        return;
    }
    if last.is_some_and(|receipt| {
        receipt.generation == *id
            && receipt.atlas_bound
            && receipt.layout_active
            && receipt.bins > 0
            && receipt.ready == receipt.bins
    }) {
        return;
    }
    let Some((view, probes)) = views
        .iter()
        .find(|(v, _)| v.retained_view_entity.main_entity == owner.eye.into())
    else {
        return;
    };
    let bound = probes.is_some_and(|p| p.binding_index_to_textures.contains(atlas));
    let key = keys
        .get(&view.retained_view_entity)
        .is_some_and(|k| k.contains(MeshPipelineKey::IRRADIANCE_VOLUME));
    let mut bins = 0;
    let mut ready = 0;
    if let Some(phase) = phases.get(&view.retained_view_entity) {
        for batch in phase
            .multidrawable_meshes
            .keys()
            .chain(phase.batchable_meshes.keys().map(|(batch, _)| batch))
            .chain(phase.unbatchable_meshes.keys().map(|(batch, _)| batch))
        {
            bins += 1;
            if matches!(
                cache.get_render_pipeline_state(batch.pipeline),
                CachedPipelineState::Ok(_)
            ) {
                ready += 1;
            }
        }
    }
    let state = RasterReceipt {
        generation: *id,
        atlas_bound: bound,
        layout_active: key,
        bins,
        ready,
    };
    if bound && key && bins > 0 && ready == bins {
        published.acknowledge(*id);
    }
    if *last != Some(state) {
        info!(
            "ray_irradiance raster space={} generation={id} bound_atlas={bound} irradiance_layout={key} opaque_bins={bins} ready_bins={ready}",
            owner.space
        );
        *last = Some(state);
    }
}

#[cfg(test)]
mod tests {
    use super::Published;

    #[test]
    fn capture_requires_the_gpu_result_of_the_current_generation() {
        let mut state = Published {
            expected: Some(11),
            ..Default::default()
        };
        state.acknowledge(10);
        assert!(!state.capture_ready());
        state.acknowledge(11);
        assert!(state.capture_ready());
        state.acknowledge(10);
        assert!(state.capture_ready());
        state.expected = None;
        assert!(!state.capture_ready());
    }
}
