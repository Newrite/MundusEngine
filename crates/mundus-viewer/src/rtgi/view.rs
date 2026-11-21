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
        render_asset::RenderAssets,
        render_phase::ViewBinnedRenderPhases,
        render_resource::{CachedPipelineState, PipelineCache},
        sync_world::MainEntity,
        texture::GpuImage,
        view::{ExtractedView, RetainedViewEntity, ViewTarget},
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
    pub field_y: [f32; 2],
    pub terrain_aabb_overlaps_field: Option<bool>,
}

pub(crate) type RouteView = (
    &'static ExtractedView,
    Option<&'static RenderViewLightProbes<IrradianceVolume>>,
    Has<ViewTarget>,
);

/// A single submitted render epoch. A prepared volume is only a candidate for
/// shading, since particular pixels can miss the field or have no covered lobes.
#[derive(Default)]
pub(crate) struct RouteReceipt {
    pub expected: u64,
    pub published: u64,
    pub acknowledged: u64,
    pub rejected_through: u64,
    pub target_ready: bool,
    pub atlas_bound: bool,
    pub irradiance_layout: bool,
    pub field_y: Option<[f32; 2]>,
    pub terrain_aabb_overlaps_field: Option<bool>,
}

impl Published {
    pub(crate) fn route_receipt(
        &self,
        views: &Query<RouteView>,
        keys: &ViewKeyCache,
        images: &RenderAssets<GpuImage>,
    ) -> RouteReceipt {
        let mut receipt = RouteReceipt {
            expected: self.expected.unwrap_or_default(),
            acknowledged: self.rendered.load(Ordering::Acquire),
            rejected_through: self.rejected.load(Ordering::Acquire),
            ..default()
        };
        let Some(volume) = &self.volume else {
            return receipt;
        };
        receipt.published = volume.generation;
        receipt.field_y = Some(volume.field_y);
        receipt.terrain_aabb_overlaps_field = volume.terrain_aabb_overlaps_field;
        if volume.generation != receipt.expected || volume.generation <= receipt.rejected_through {
            return receipt;
        }
        let owner = RetainedViewEntity::new(volume.owner.eye.into(), None, 0);
        let Some((view, probes, target_ready)) = views
            .iter()
            .find(|(view, _, _)| view.retained_view_entity == owner)
        else {
            return receipt;
        };
        receipt.target_ready = target_ready;
        receipt.atlas_bound = probes.is_some_and(|probes| {
            probes.binding_index_to_textures.contains(&volume.atlas)
                && probes
                    .main_entity_to_render_light_probe_index
                    .contains_key(&MainEntity::from(volume.probe))
                && images.get(volume.atlas).is_some()
        });
        receipt.irradiance_layout = keys
            .get(&view.retained_view_entity)
            .is_some_and(|key| key.contains(MeshPipelineKey::IRRADIANCE_VOLUME));
        receipt
    }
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
pub(crate) struct RasterReceipt {
    generation: u64,
    atlas_bound: bool,
    layout_active: bool,
    bins: usize,
    ready: usize,
}

// A completed ray dispatch alone cannot witness the raster consumer. Check the
// exact bound atlas, the main view's layout, and the pipelines of queued draws.
pub(crate) fn observe(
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
