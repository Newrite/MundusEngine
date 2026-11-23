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
        sync_world::MainEntity,
        view::{ExtractedView, RetainedViewEntity},
    },
};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use std::time::{Duration, Instant};

type ViewerCameras = Or<(With<MainEye>, With<PortalEye>)>;

#[derive(Default, Resource)]
pub(super) struct FlightReceiver(Option<FlightSample>);

#[derive(Clone, Copy)]
struct FlightSample {
    row: u64,
    field_revision: u64,
    requested: Option<Vec3>,
    bounds: mundus_world::Bounds,
    retaining: bool,
    anchor: Option<FlightAnchor>,
}

#[derive(Clone, Copy)]
struct FlightAnchor {
    generation: u64,
    point: Vec3,
    submitted: Instant,
    max_age: Duration,
}

impl FlightAnchor {
    fn at_bind(self, generation: u64, now: Instant) -> Option<(Vec3, u128)> {
        let age = now.checked_duration_since(self.submitted)?;
        (self.generation == generation && age <= self.max_age)
            .then_some((self.point, age.as_millis()))
    }
}

pub(super) fn install_flight_receipt(app: &mut App) {
    app.sub_app_mut(RenderApp)
        .init_resource::<FlightReceiver>()
        .add_systems(ExtractSchedule, extract_flight_receiver);
}

fn extract_flight_receiver(
    route: Extract<Option<Res<crate::route::TerrainFlightRoute>>>,
    exterior: Extract<Res<super::exterior::Exterior>>,
    receiver: Extract<Res<super::receiver::Receiver>>,
    rt: Extract<Res<super::Runtime>>,
    published: Extract<Res<Published>>,
    mut receipt: ResMut<FlightReceiver>,
) {
    receipt.0 = route
        .as_ref()
        .zip(exterior.ready.as_ref())
        .map(|(route, input)| {
            let anchor = published.volume.as_ref().filter(|_| {
                bevy::log::tracing::enabled!(target: "mundus_viewer::rtgi::receiver", bevy::log::Level::DEBUG)
            }).and_then(|volume| {
                if volume.generation != rt.serial || published.expected != Some(rt.serial) {
                    return None;
                }
                let (point, submitted) =
                    receiver.diagnostic_anchor(&volume.owner, exterior.serial, input)?;
                Some(FlightAnchor {
                    generation: volume.generation,
                    point,
                    submitted,
                    max_age: rt.settings.receiver?.max_age(),
                })
            });
            FlightSample {
                row: route.recorded_rows(),
                field_revision: exterior.serial,
                requested: receiver.target(),
                bounds: input.region.field,
                retaining: exterior.retaining,
                anchor,
            }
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
    pub physical: super::atlas::Physical,
    pub probe: Entity,
}

impl Published {
    /// Snapshot of the extracted publication for this eye. Qualification still
    /// needs the current view's probe bindings, and a fragment may sample none.
    pub(crate) fn diagnostic_volume(&self, eye: Entity) -> Option<(u64, Entity, AssetId<Image>)> {
        let volume = self.volume.as_ref()?;
        (volume.owner.eye == eye
            && self.expected == Some(volume.generation)
            && volume.owner.dispatch_current(self, volume.generation))
        .then_some((volume.generation, volume.probe, volume.atlas))
    }

    pub(crate) fn capture_ready(&self) -> bool {
        self.volume.as_ref().is_none_or(|v| v.owner.draws_current())
            && self
                .expected
                .is_some_and(|id| id == self.rendered.load(Ordering::Acquire) && !self.rejected(id))
    }
    pub(crate) fn bound_generation(&self) -> Option<u64> {
        self.volume
            .as_ref()
            .map(|v| v.generation)
            .filter(|_| self.capture_ready() && self.volume_ready())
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
    inspect_deferred: Option<Res<crate::render::viewport_depth::DeferredProbeReadback>>,
    shared_updates: Option<Res<crate::render::shared_updates::SharedUpdates>>,
    mut last: Local<Option<RasterReceipt>>,
) {
    let Some(Volume {
        owner,
        generation: id,
        atlas,
        probe,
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
        .filter(|s| s.field_revision == owner.exterior_revision);
    // Streamed deferred receivers can arrive after an unrelated forward bin is ready.
    if row.is_none()
        && inspect_deferred.is_none()
        && last.is_some_and(|receipt| receipt.generation == *id && receipt.ready())
    {
        return;
    }
    let Some((eye, view, probes, mixed)) = views.iter().find(|(_, v, ..)| {
        v.retained_view_entity == RetainedViewEntity::new(owner.eye.into(), None, 0)
    }) else {
        return;
    };
    let bound = probes.is_some_and(|p| {
        if owner.skin_pose.is_some() {
            p.active_coverage_probe(MainEntity::from(*probe), *atlas)
                .is_some()
        } else {
            p.binding_index_to_textures.contains(atlas)
        }
    });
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
        if let Some(updates) = shared_updates
            && !last.is_some_and(|previous| previous.generation == *id && previous.ready())
        {
            info!(
                app_frame = updates.frame(),
                generation = *id,
                "lighting trace bound receiver"
            );
        }
        if let Some(s) = row {
            // A listed atlas can be shared. Require the exact published probe
            // on the current view as well as the same retained field owner.
            let anchor = s
                .anchor
                .filter(|_| {
                    published.expected == Some(*id)
                        && owner.dispatch_current(&published, *id)
                        && probes.is_some_and(|p| {
                            p.active_coverage_probe(MainEntity::from(*probe), *atlas)
                                .is_some()
                        })
                })
                .and_then(|a| a.at_bind(*id, Instant::now()));
            debug!(target:"mundus_viewer::rtgi::receiver",
                "ray_irradiance bound_receiver flight_row={} generation={id} receiver={:?} inside_field={} deferred_irradiance={lighting:?} deferred_opaque={opaque} deferred_masked={masked} field_revision={} retaining={} anchor={:?} anchor_generation={:?} anchor_age_ms={:?}",
                s.row, s.requested, s.requested.is_some_and(|p| s.bounds.contains(p.to_array())),
                s.field_revision, s.retaining, anchor.map(|(p, _)| p), anchor.map(|_| *id), anchor.map(|(_, age)| age));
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
    fn anchor_receipt_ages_from_the_original_depth_and_rejects_other_generations() {
        use super::{Duration, FlightAnchor, Instant, Vec3};
        let now = Instant::now();
        let anchor = FlightAnchor {
            generation: 42,
            point: Vec3::Y,
            submitted: now,
            max_age: Duration::from_millis(100),
        };
        assert_eq!(
            anchor.at_bind(42, now + Duration::from_millis(100)),
            Some((Vec3::Y, 100))
        );
        assert_eq!(anchor.at_bind(43, now), None);
        assert_eq!(anchor.at_bind(42, now + Duration::from_millis(101)), None);
        assert_eq!(anchor.at_bind(42, now - Duration::from_millis(1)), None);
    }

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
