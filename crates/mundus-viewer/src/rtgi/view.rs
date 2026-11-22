use super::Owner;
use crate::render::{MainEye, PortalEye};
use bevy::{
    core_pipeline::{
        core_3d::Opaque3d,
        deferred::{
            AlphaMask3dDeferred, Opaque3dDeferred, copy_lighting_id::DeferredLightingIdDepthTexture,
        },
        prepass::{DeferredPrepass, ViewPrepassTextures},
    },
    ecs::system::SystemParam,
    light::IrradianceVolume,
    pbr::{
        MeshPipelineKey, MeshViewBindGroup, RenderViewLightProbes, RetainLightProbeLayout,
        ViewKeyCache,
        deferred::{DeferredLightingPipeline, PbrDeferredLightingDepthId},
    },
    prelude::*,
    render::{
        Extract, ExtractSchedule, RenderApp,
        extract_component::ComponentUniforms,
        extract_resource::ExtractResource,
        render_phase::{BinnedPhaseItem, BinnedRenderPhase, ViewBinnedRenderPhases},
        render_resource::{CachedRenderPipelineId, PipelineCache},
        view::{ExtractedView, RetainedViewEntity},
    },
};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

type ViewerCameras = Or<(With<MainEye>, With<PortalEye>)>;

#[derive(Default, Resource)]
pub(super) struct FlightReceiver(Option<(u64, u64, Option<Vec3>, mundus_world::Bounds)>);

pub(super) fn install_flight_receipt(app: &mut App) {
    app.sub_app_mut(RenderApp)
        .init_resource::<FlightReceiver>()
        .add_systems(ExtractSchedule, extract_flight_receiver);
}

fn extract_flight_receiver(
    route: Extract<Option<Res<crate::route::TerrainFlightRoute>>>,
    exterior: Extract<Res<super::exterior::Exterior>>,
    receiver: Extract<Res<super::receiver::Receiver>>,
    mut receipt: ResMut<FlightReceiver>,
) {
    receipt.0 = route
        .as_ref()
        .zip(exterior.ready.as_ref())
        .map(|(route, input)| {
            (
                route.recorded_rows(),
                exterior.serial,
                receiver.target(),
                input.region.field,
            )
        });
}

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
    pub(super) grass: Option<super::grass::Request>,
    pub(super) expected: Option<u64>,
    /// A valid but unlit result still serves its own field. Once demand moves,
    /// a dark completion yields immediately to the latest receiver.
    pub(super) dark: Option<u64>,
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
    /// Snapshot of the extracted publication for this eye. Qualification still
    /// needs the current view's probe bindings, and a fragment may sample none.
    pub(crate) fn diagnostic_volume(&self, eye: Entity) -> Option<(u64, AssetId<Image>)> {
        let volume = self.volume.as_ref()?;
        (volume.owner.eye == eye
            && self.expected == Some(volume.generation)
            && volume.owner.dispatch_current(self, volume.generation))
        .then_some((volume.generation, volume.atlas))
    }

    pub(crate) fn capture_ready(&self) -> bool {
        self.volume.as_ref().is_none_or(|v| v.owner.draws_current())
            && self
                .expected
                .is_some_and(|id| id == self.rendered.load(Ordering::Acquire) && !self.rejected(id))
    }
    pub(crate) fn volume_ready(&self) -> bool {
        self.volume
            .as_ref()
            .is_some_and(|v| self.expected == Some(v.generation))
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
    deferred_bins: usize,
    deferred_ready: usize,
    deferred_lighting: Option<bool>,
}

impl RasterReceipt {
    fn ready(self) -> bool {
        self.atlas_bound
            && self.layout_active
            && self.bins + self.deferred_bins > 0
            && self.ready == self.bins
            && self.deferred_ready == self.deferred_bins
            && self.deferred_lighting != Some(false)
    }
}

fn count<P: BinnedPhaseItem>(
    phase: Option<&BinnedRenderPhase<P>>,
    cache: &PipelineCache,
    pipeline: impl Fn(&P::BatchSetKey) -> CachedRenderPipelineId,
) -> (usize, usize) {
    let Some(phase) = phase else { return (0, 0) };
    phase
        .multidrawable_meshes
        .keys()
        .chain(phase.batchable_meshes.keys().map(|(k, _)| k))
        .chain(phase.unbatchable_meshes.keys().map(|(k, _)| k))
        .fold((0, 0), |(total, ready), key| {
            (
                total + 1,
                ready + usize::from(cache.get_render_pipeline(pipeline(key)).is_some()),
            )
        })
}

type LightingViews<'w, 's> = Query<
    'w,
    's,
    (
        &'static DeferredLightingPipeline,
        &'static ViewPrepassTextures,
    ),
    (
        With<MeshViewBindGroup>,
        With<DeferredLightingIdDepthTexture>,
    ),
>;

type ProbeView = (
    Entity,
    &'static ExtractedView,
    Option<&'static RenderViewLightProbes<IrradianceVolume>>,
    Has<DeferredPrepass>,
);

#[derive(SystemParam)]
pub(super) struct DeferredInputs<'w, 's> {
    opaque: Res<'w, ViewBinnedRenderPhases<Opaque3dDeferred>>,
    masked: Res<'w, ViewBinnedRenderPhases<AlphaMask3dDeferred>>,
    lighting: LightingViews<'w, 's>,
    ids: Res<'w, ComponentUniforms<PbrDeferredLightingDepthId>>,
}

impl DeferredInputs<'_, '_> {
    fn lighting_ready(&self, eye: Entity, cache: &PipelineCache) -> bool {
        let Ok((pipeline, textures)) = self.lighting.get(eye) else {
            return false;
        };
        if cache.get_render_pipeline(pipeline.pipeline_id).is_none() {
            return false;
        }
        // The fullscreen pass has its own specialization. The view key alone
        // cannot prove that the compiled lighting shader samples irradiance.
        textures.deferred.is_some()
            && textures.deferred_lighting_pass_id.is_some()
            && self.ids.uniforms().binding().is_some()
            && cache
                .get_render_pipeline_descriptor(pipeline.pipeline_id)
                .fragment
                .as_ref()
                .is_some_and(|f| f.shader_defs.contains(&"IRRADIANCE_VOLUME".into()))
    }
}

// A completed ray dispatch alone cannot witness the raster consumer. Check the
// exact bound atlas, the main view's layout, and the pipelines of queued draws.
#[expect(
    clippy::too_many_arguments,
    reason = "The current raster receipt joins separately prepared view, phase, pipeline and optional flight state"
)]
pub(super) fn observe(
    published: Res<Published>,
    views: Query<ProbeView>,
    keys: Res<ViewKeyCache>,
    phases: Res<ViewBinnedRenderPhases<Opaque3d>>,
    deferred: DeferredInputs,
    cache: Res<PipelineCache>,
    flight: Option<Res<FlightReceiver>>,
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
    let row = flight
        .as_ref()
        .and_then(|s| s.0)
        .filter(|(_, rev, _, _)| *rev == owner.exterior_revision);
    if row.is_none() && last.is_some_and(|receipt| receipt.generation == *id && receipt.ready()) {
        return;
    }
    let Some((eye, view, probes, mixed)) = views.iter().find(|(_, v, ..)| {
        v.retained_view_entity == RetainedViewEntity::new(owner.eye.into(), None, 0)
    }) else {
        return;
    };
    let bound = probes.is_some_and(|p| p.binding_index_to_textures.contains(atlas));
    let key = keys
        .get(&view.retained_view_entity)
        .is_some_and(|k| k.contains(MeshPipelineKey::IRRADIANCE_VOLUME));
    let owner_view = &view.retained_view_entity;
    let (bins, ready) = count(phases.get(owner_view), &cache, |batch| batch.pipeline);
    let ((opaque, opaque_ready), (masked, masked_ready), lighting) = if mixed {
        (
            count(deferred.opaque.get(owner_view), &cache, |b| b.pipeline),
            count(deferred.masked.get(owner_view), &cache, |b| b.pipeline),
            Some(deferred.lighting_ready(eye, &cache)),
        )
    } else {
        ((0, 0), (0, 0), None)
    };
    let state = RasterReceipt {
        generation: *id,
        atlas_bound: bound,
        layout_active: key,
        bins,
        ready,
        deferred_bins: opaque + masked,
        deferred_ready: opaque_ready + masked_ready,
        deferred_lighting: lighting,
    };
    if state.ready() {
        published.acknowledge(*id);
        if let Some((row, _, point, bounds)) = row {
            debug!(target:"mundus_viewer::rtgi::receiver",
                "ray_irradiance bound_receiver flight_row={row} generation={id} receiver={point:?} inside_field={} deferred_irradiance={lighting:?} deferred_opaque={opaque} deferred_masked={masked}",
                point.is_some_and(|p|bounds.contains(p.to_array())));
        }
    }
    if *last != Some(state) {
        info!(
            "ray_irradiance raster space={} generation={id} bound_atlas={bound} irradiance_layout={key} opaque_bins={bins} ready_bins={ready} deferred_opaque={opaque}/{opaque_ready} deferred_masked={masked}/{masked_ready} deferred_irradiance_pipeline={lighting:?}",
            owner.space
        );
        *last = Some(state);
    }
}

#[cfg(test)]
mod tests {
    use super::Published;

    #[test]
    fn deferred_receivers_need_their_geometry_and_fullscreen_irradiance_pipeline() {
        let mut r = super::RasterReceipt {
            generation: 1,
            atlas_bound: true,
            layout_active: true,
            bins: 1,
            ready: 1,
            deferred_bins: 2,
            deferred_ready: 1,
            deferred_lighting: Some(true),
        };
        assert!(!r.ready());
        r.deferred_ready = 2;
        r.deferred_lighting = Some(false);
        assert!(!r.ready());
        r.deferred_lighting = Some(true);
        r.bins = 0;
        r.ready = 0;
        assert!(r.ready());
        r.deferred_bins = 0;
        r.deferred_ready = 0;
        assert!(!r.ready());
    }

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
