//! Frame-local ownership of spatial shadow draws. QueueMeshes commits a whole
//! selection or leaves its current visible sources with the ordinary phase.
use super::{*, canopy::C3_GATE_TRACE};
use crate::render::directional_shadow_source::{RegionalShadowQueueCoverage, StaticShadowPlans};
use bevy_app::App;
use bevy_camera::Camera;
use bevy_ecs::{
    entity::EntityHashMap,
    system::{SystemParamItem, lifetimeless::SRes},
};
use bevy_light::{
    Cascades, DirectionalLight, DirectionalLightShadowMap,
    directional_shadow_candidates::{DirectionalShadowView, restore_deferred_regional_casters},
    shadow_spatial::DirectionalRegionalCasters,
};
use bevy_math::Vec3;
use bevy_render::{
    RenderApp, RenderExtractionHandoffs, RenderStartup,
    camera::MipBias,
    render_phase::{InputUniformIndex, RenderCommand, RenderCommandResult},
};
use bevy_transform::components::GlobalTransform;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::atomic::AtomicBool,
};

/// Exact current offers published before CPU page visibility.
#[derive(Resource, Default)]
pub struct RegionalCanopyHandoff(Vec<RegionalCanopyOffer>);

impl RegionalCanopyHandoff {
    pub fn replace(&mut self, offers: impl IntoIterator<Item = RegionalCanopyOffer>) {
        self.0.clear();
        self.0.extend(offers);
    }
}

/// Enable the early C3 page handoff with pre-extraction stock repair.
pub fn install_regional_canopy_handoff(app: &mut App) -> bool {
    let Some(render) = app.get_sub_app_mut(RenderApp) else {
        return false;
    };
    render.world_mut().init_resource::<RenderExtractionHandoffs>();
    render.world_mut().resource_mut::<RenderExtractionHandoffs>().register(pin_regional_canopies);
    render.add_systems(RenderStartup, reset_regional_backing);
    app.init_resource::<RegionalCanopyHandoff>()
        .init_resource::<DirectionalRegionalCasters>();
    true
}

#[derive(Default, Resource)]
struct PinnedRegionalCanopies(BTreeMap<DirectionalShadowView, PinnedView>);

struct PinnedView {
    pipeline_id: CachedRenderPipelineId,
    pipeline: RenderPipeline,
    draws: Vec<(RegionalCanopyOffer, Arc<canopy::Resident>)>,
}

fn reset_regional_backing(
    queued: Option<ResMut<QueuedDirectionalForest>>,
    geometry: Option<ResMut<ForestCanopyGeometry>>,
) {
    if let Some(mut queued) = queued {
        queued.1.clear();
    }
    if let Some(mut geometry) = geometry {
        geometry.reset_device();
    }
}

fn pin_regional_canopies(main: &mut World, render: &mut World, ready: bool) {
    #[cfg(feature = "trace")]
    let _span = tracing::info_span!("regional_canopy.handoff").entered();
    let requested = main.get_resource::<RegionalCanopyHandoff>();
    let mut pinned = PinnedRegionalCanopies::default();
    let mut protected = BTreeSet::new();
    let compatible = ready
        && !render.contains_resource::<crate::DirectionalDepthHistory>()
        && !render.contains_resource::<StaticShadowPlans>()
        && !render.contains_resource::<ForestShadowPacket>()
        && !render.contains_resource::<LateDirectionalShadowRefinement>()
        && !render.contains_resource::<crate::ShadowLayerDrawProbe>()
        && render.get_resource::<crate::ShadowMaskBypass>().is_none_or(|b| b.view.is_none())
        && render.get_resource::<ForestDirectionalOrder>()
            .is_none_or(|order| *order == ForestDirectionalOrder::Suffix);
    if ready
        && let Some(requests) = requested
        && requests.0.first().is_some_and(|offer| offer.startup)
        && let Some(frame) = main.get_resource::<FrameCount>()
    {
        let max_buffer = render.get_resource::<RenderDevice>()
            .map_or(u64::MAX, |device| device.limits().max_buffer_size);
        let supported = compatible
            && render.get_resource::<PrepassPipeline>()
                .is_none_or(|prepass| prepass.depth_clip_control_supported)
            && render.get_resource::<ForestCanopyGeometry>()
                .is_none_or(|geometry| !geometry.pipeline_failed(render));
        for offer in &requests.0 {
            let view = DirectionalShadowView {
                camera: offer.eye.id(),
                light: offer.sun.id(),
            };
            if !supported || !offer.mesh.fits_buffer(max_buffer)
                || (main.get::<Camera>(view.camera).is_some() && !handoff_view_supported(main, view))
            {
                offer.reject(frame.0);
            }
        }
    }
    if compatible
        && let Some(requests) = requested
        && let Some(geometry) = render.get_resource::<ForestCanopyGeometry>()
        && let Some((pipeline_id, pipeline)) = geometry.ready_pipeline(render)
    {
        let mut projections = BTreeMap::new();
        for offer in &requests.0 {
            let view = DirectionalShadowView {
                camera: offer.eye.id(),
                light: offer.sun.id(),
            };
            let Some((clip, projection)) = *projections
                .entry(view)
                .or_insert_with(|| current_handoff_projection(main, render, view))
            else {
                continue;
            };
            if offer.clip_from_world != clip || !offer.mesh.eligible(projection) {
                continue;
            }
            if offer.retains_stock_coverage() {
                protected.insert(offer.mesh.fingerprint);
            }
        }
        if let Some(mut geometry) = render.get_resource_mut::<ForestCanopyGeometry>() {
            geometry.reclaim(
                requests.0.iter().map(|offer| offer.mesh.fingerprint),
                |key| protected.contains(key),
            );
        }
        let geometry = render.resource::<ForestCanopyGeometry>();
        for offer in &requests.0 {
            let view = DirectionalShadowView {
                camera: offer.eye.id(),
                light: offer.sun.id(),
            };
            let Some((clip, projection)) = projections.get(&view).copied().flatten() else {
                continue;
            };
            if offer.clip_from_world != clip || !offer.mesh.eligible(projection) {
                continue;
            }
            if let Some(resident) = geometry.ready_regional(offer) {
                let current = pinned.0.entry(view).or_insert_with(|| PinnedView {
                    pipeline_id,
                    pipeline: pipeline.clone(),
                    draws: Vec::new(),
                });
                if !current.draws.iter().any(|(prior, _)| prior.overlaps(offer)) {
                    current.draws.push((offer.clone(), resident));
                }
            }
        }
    } else if let Some(requests) = requested
        && let Some(mut geometry) = render.get_resource_mut::<ForestCanopyGeometry>()
    {
        geometry.reclaim(
            requests.0.iter().map(|offer| offer.mesh.fingerprint),
            |_| false,
        );
    }
    restore_deferred_regional_casters(main, |view, region| {
        pinned.0.get(&view).is_some_and(|view|
            view.draws.iter().any(|(offer, _)| offer.mesh.fingerprint == region))
    });
    render.insert_resource(pinned);
}

fn current_handoff_projection(
    main: &World,
    render: &World,
    view: DirectionalShadowView,
) -> Option<([u32; 16], canopy::CanopyProjection)> {
    let camera = main.get::<Camera>(view.camera)?;
    let light = main.get::<DirectionalLight>(view.light)?;
    let cascades = &main.get::<Cascades>(view.light)?.cascades;
    let cascade = cascades.get(&view.camera)?.get(3)?;
    if !camera.is_active || !light.shadow_maps_enabled
        || !handoff_view_supported(main, view)
        || cascade.shared_with.is_some()
        || cascades.values().any(|cascades| cascades.get(3)
            .is_some_and(|cascade| cascade.shared_with == Some(view.camera)))
    {
        return None;
    }
    let limit = render.get_resource::<RenderDevice>()?.limits().max_texture_dimension_2d;
    let size = main.get_resource::<DirectionalLightShadowMap>()?.size.min(limit as usize) as u32;
    let clip = cascade.clip_from_world;
    let light_up = main.get::<GlobalTransform>(view.light)?.back().dot(Vec3::Y);
    let projection = canopy::CanopyProjection::from_clip(clip, [size; 2], light_up)?;
    Some((clip.to_cols_array().map(f32::to_bits), projection))
}

fn handoff_view_supported(main: &World, view: DirectionalShadowView) -> bool {
    main.get::<NoIndirectDrawing>(view.camera).is_some()
        && main.get::<OcclusionCulling>(view.camera).is_none()
        && main.get::<OcclusionCulling>(view.light).is_none()
        && main.get::<crate::PlanarDepthRetention>(view.camera).is_none()
        && main.get::<MipBias>(view.camera).is_none_or(|bias| bias.0 == 0.)
}

/// A producer will refine primary C3 source groups after queueing.
#[derive(Resource)]
pub struct LateDirectionalShadowRefinement;

struct Draw {
    #[cfg(feature = "render-debug")]
    mesh: AssetId<Mesh>,
    #[cfg(feature = "render-debug")]
    storage: MainEntity,
    pipeline_id: CachedRenderPipelineId,
    pipeline: RenderPipeline,
    model: BindGroup,
    material: BindGroup,
    vertex: Buffer,
    vertex_offset: u64,
    index: Buffer,
    format: IndexFormat,
    indices: Range<u32>,
    instances: Range<u32>,
}

#[derive(Default, Debug)]
struct CanopyAdmission {
    offered: usize,
    admitted: usize,
    white_placeholder_admitted: usize,
    outside_quality: usize,
    no_source_support: usize,
    waiting_geometry: usize,
    waiting_mask_binding: usize,
    conflicting_canopies: usize,
}

struct CanopyDraw {
    #[cfg(feature = "render-debug")]
    fingerprint: [u8; 32],
    pipeline_id: CachedRenderPipelineId,
    pipeline: RenderPipeline,
    resident: Arc<canopy::Resident>,
}

pub(crate) struct RegionalView {
    submission: canopy::RegionalCanopySubmission,
    committed: bool,
    pipeline_id: CachedRenderPipelineId,
    pipeline: RenderPipeline,
    view_group: BindGroup,
    view_offset: u32,
    draws: Vec<RegionalDraw>,
    initial_groups: Option<MainEntityHashMap<usize>>,
}

struct RegionalDraw {
    fingerprint: [u8; 32],
    receipt: Arc<RegionalCanopyReceipt>,
    resident: Arc<canopy::Resident>,
    excluded: Arc<[Entity]>,
    stock_independent: bool,
}

impl RegionalView {
    fn prepare(
        world: &World,
        cuts: &ForestDirectionalCuts,
        stamp: &ShadowOverlayView,
        geometry: &mut ForestCanopyGeometry,
        pinned: Option<&PinnedView>,
        trace_gate: bool,
    ) -> Option<Self> {
        #[cfg(feature = "trace")]
        let _span = tracing::info_span!("regional_canopy.prepare").entered();
        let mut offers = cuts.regional_for(stamp.retained, stamp.clip_from_world).peekable();
        if pinned.is_none() {
            offers.peek()?;
        }
        let unavailable = |gate| {
            if trace_gate {
                tracing::trace!(target: C3_GATE_TRACE, frame = stamp.frame, view = ?stamp.view, gate,
                    "C3 canopy view unavailable");
            }
        };
        let prepass = world.get_resource::<PrepassViewBindGroup>()
            .or_else(|| { unavailable("prepass_resource"); None })?;
        let Some(LightEntity::Directional { light_entity, .. }) = world.get::<LightEntity>(stamp.view) else {
            unavailable("directional_light_entity");
            return None;
        };
        let light = world.get::<ExtractedDirectionalLight>(*light_entity)
            .or_else(|| { unavailable("extracted_light"); None })?;
        let eye = stamp.retained.auxiliary_entity
            .or_else(|| { unavailable("camera_entity"); None })?.id();
        if prepass.no_motion_frame != Some(stamp.frame)
            || light.cascades.values().any(|maps| maps.get(3)
                .is_some_and(|map| map.shared_with == Some(eye)))
            || world.contains_resource::<crate::DirectionalDepthHistory>()
            || world.contains_resource::<LateDirectionalShadowRefinement>()
        {
            unavailable(if prepass.no_motion_frame != Some(stamp.frame) {
                "prepass_frame"
            } else {
                "view_compatibility"
            });
            return None;
        }
        let view_group = prepass.no_motion_vectors.as_ref()
            .or_else(|| { unavailable("prepass_binding"); None })?.clone();
        let view_offset = world.get::<ViewUniformOffset>(stamp.view)
            .or_else(|| { unavailable("view_uniform"); None })?.offset;
        let projection = canopy::CanopyProjection::current(world, stamp)
            .or_else(|| { unavailable("projection"); None })?;
        let pipeline = if let Some(pinned) = pinned {
            Some((pinned.pipeline_id, pinned.pipeline.clone()))
        } else {
            let pipeline = geometry.pipeline(world);
            if pipeline.is_none() && trace_gate {
                geometry.trace_regional_pipeline(world, stamp.frame);
            }
            pipeline
        };
        let device = world.get_resource::<RenderDevice>()?;
        let mut accepted: Vec<&RegionalCanopyOffer> = Vec::new();
        let mut draws = Vec::new();
        let mut eligible_offers = 0;
        let mut waiting_uploads = 0;
        let mut first_upload_gate = None;
        if let Some(pinned) = pinned {
            for (offer, resident) in &pinned.draws {
                draws.push(RegionalDraw {
                    fingerprint: offer.mesh.fingerprint,
                    receipt: offer.receipt.clone(),
                    resident: resident.clone(),
                    excluded: offer.excluded.clone(),
                    stock_independent: true,
                });
                accepted.push(offer);
            }
        }
        for offer in offers {
            // Mesh preparation has no dependency on stock view membership,
            // model buffers, material preparation or stock pipeline specialization.
            if !offer.mesh.eligible(projection) {
                continue;
            }
            if trace_gate {
                eligible_offers += 1;
            }
            let overlaps = accepted.iter().any(|prior| prior.overlaps(offer));
            if overlaps && offer.receipt.ready() {
                continue;
            }
            let resident = match geometry.regional(device, &offer.mesh) {
                Ok(resident) => resident,
                Err(reason) => {
                    if reason.needs_stock() {
                        offer.reject(stamp.frame);
                    }
                    if trace_gate && !overlaps {
                        waiting_uploads += 1;
                        first_upload_gate.get_or_insert(reason);
                    }
                    continue;
                }
            };
            offer.receipt.prepare(&resident, stamp.frame);
            // A parent can finish uploading while its ready children own this pass.
            if overlaps {
                continue;
            }
            draws.push(RegionalDraw {
                fingerprint: offer.mesh.fingerprint,
                receipt: offer.receipt.clone(),
                resident,
                excluded: offer.excluded.clone(),
                stock_independent: false,
            });
            accepted.push(offer);
        }
        if trace_gate {
            let pipeline_ready = pipeline.is_some();
            tracing::trace!(target: C3_GATE_TRACE, frame = stamp.frame, view = ?stamp.view, pipeline_ready,
                eligible_offers, waiting_uploads, ?first_upload_gate, prepared_draws = draws.len(),
                "C3 canopy geometry gate");
        }
        if draws.is_empty() {
            return None;
        }
        let (pipeline_id, pipeline) = pipeline?;
        Some(Self {
            submission: canopy::RegionalCanopySubmission {
                view: stamp.retained,
                clip: stamp.clip_from_world,
                frame: stamp.frame,
                stock_independent: false,
            },
            committed: false,
            pipeline_id,
            pipeline,
            view_group,
            view_offset,
            draws,
            initial_groups: None,
        })
    }

    pub(crate) fn rosters(&self) -> impl Iterator<Item = ([u8; 32], &Arc<[Entity]>)> {
        self.draws.iter().map(|draw| (draw.fingerprint, &draw.excluded))
    }

    pub(crate) fn take_initial_groups(&mut self) -> Option<MainEntityHashMap<usize>> {
        self.initial_groups.take()
    }

    pub(crate) fn record<'a>(&'a self, pass: &mut TrackedRenderPass<'a>) {
        pass.with_forest_proxy_draws(|pass| {
            pass.set_item_pipeline(self.pipeline_id, &self.pipeline);
            pass.set_bind_group(0, &self.view_group, &[self.view_offset]);
            for draw in &self.draws {
                let resident = &draw.resident;
                pass.set_vertex_buffer(0, resident.buffer.slice(..resident.index_offset));
                pass.set_index_buffer(resident.buffer.slice(resident.index_offset..), IndexFormat::Uint32);
                pass.draw_indexed(0..resident.index_count, 0, 0..1);
                #[cfg(feature = "render-debug")]
                if let Some(receipt) = pass.submitted_geometry() {
                    receipt.proxies.push(bevy_render::render_phase::SubmittedProxy {
                        owner: "regional_directional_canopy",
                        fingerprint: draw.fingerprint,
                        indices: resident.index_count,
                        covered_sources: Some(draw.excluded.len()),
                    });
                }
            }
        });
    }

    pub(crate) fn certify_fragment_class(
        &self,
        classes: &mut bevy_render::render_phase::FragmentClasses,
    ) {
        // The regional pipeline is position-only and has no fragment stage.
        // It lives outside the stock phase bins the observer otherwise inspects.
        classes.certify(self.pipeline.id(), false);
    }

    pub(crate) fn completion(&self, view: Entity) -> impl FnOnce() + Send + 'static {
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(
                frame = self.submission.frame,
                ?view,
                excluded_group_claims = self
                    .draws
                    .iter()
                    .map(|draw| draw.excluded.len())
                    .sum::<usize>(),
                canopy_draws = self.draws.len(),
                stock_independent_draws = self.draws.iter().filter(|draw| draw.stock_independent).count(),
                empty_stock_roster_draws = self.draws.iter().filter(|draw| draw.excluded.is_empty()).count(),
                proxy_indices = self.draws.iter().map(|draw| u64::from(draw.resident.index_count)).sum::<u64>(),
                "independent regional canopy physical cut");
        }
        let submission = self.submission;
        let receipts: Vec<_> = self
            .draws
            .iter()
            .map(|draw| {
                (
                    draw.receipt.clone(),
                    Arc::downgrade(&draw.resident),
                    draw.stock_independent,
                )
            })
            .collect();
        move || {
            for (receipt, resident, stock_independent) in receipts {
                receipt.record(
                    canopy::RegionalCanopySubmission {
                        stock_independent,
                        ..submission
                    },
                    resident,
                );
            }
        }
    }
}

enum SelectionDraws {
    Forest(Vec<Draw>),
    Canopy(CanopyDraw),
}

struct Selection {
    carrier: (Entity, MainEntity),
    batch: crate::ShadowBatchSetKey,
    bin: ShadowBinKey,
    draws: SelectionDraws,
    stock_indices: u64,
    receipt: Arc<ForestDirectionalReceipt>,
    issued: AtomicBool,
}

pub(crate) struct View {
    ownership: Ownership,
    view_group: BindGroup,
    view_offset: u32,
    empty_group: BindGroup,
    pub(crate) covered: Arc<CoveredShadowCasters>,
    ordinary_covered: CoveredShadowCasters,
    canopy_covered: Arc<CoveredShadowCasters>,
    canopies: Vec<canopy::ForestCanopyBinding>,
    selections: MainEntityHashMap<Selection>,
}

struct Ownership {
    frame: u32,
    committed: bool,
    refused: Vec<Arc<ForestDirectionalReceipt>>,
    unprofitable: Vec<(Arc<ForestDirectionalReceipt>, usize)>,
}

impl Ownership {
    fn commit(&mut self, frame: u32, available: bool) -> bool {
        self.committed = self.frame == frame && available;
        for (receipt, cohort) in &self.unprofitable {
            tracing::debug!(target: "mundus_forest_directional_admission", frame,
                plan_frame = self.frame, available, committed = self.committed,
                receipt = ?Arc::as_ptr(receipt), cohort, "directional forest comparison commit");
        }
        if self.committed {
            for receipt in &self.refused {
                receipt.refuse(frame);
            }
            for (receipt, cohort) in &self.unprofitable {
                receipt.decline_unprofitable(frame, *cohort);
            }
        }
        self.committed
    }
}

impl View {
    pub(crate) fn queue(&self, phase: &mut BinnedRenderPhase<Shadow>) {
        for selection in self.selections.values() {
            phase.add(
                selection.batch.clone(),
                selection.bin.clone(),
                selection.carrier,
                InputUniformIndex(0),
                BinnedRenderPhaseType::NonMesh,
            );
        }
    }
    pub(crate) fn carriers(&self) -> impl Iterator<Item = MainEntity> + '_ {
        self.selections.keys().copied()
    }
    pub(crate) fn begin_pass(&self) {
        for selection in self.selections.values() {
            selection.issued.store(false, Ordering::Release);
        }
    }
    pub(crate) fn completion(
        &self,
        view: Entity,
        counts: Option<&DrawCommandCensus>,
    ) -> Option<impl FnOnce() + Send + 'static> {
        let receipts: Vec<_> = self
            .selections
            .values()
            .filter(|s| s.issued.load(Ordering::Acquire))
            .map(|s| s.receipt.clone())
            .collect();
        let frame = self.ownership.frame;
        if tracing::enabled!(tracing::Level::DEBUG) {
            let omitted_indices = self
                .selections
                .values()
                .filter(|s| s.issued.load(Ordering::Acquire))
                .map(|s| s.stock_indices)
                .sum::<u64>();
            let (draws, indices) = self
                .selections
                .values()
                .filter(|s| s.issued.load(Ordering::Acquire))
                .map(|selection| match &selection.draws {
                    SelectionDraws::Forest(draws) => (
                        draws.len(),
                        draws
                            .iter()
                            .map(|draw| draw.indices.len() as u64 * draw.instances.len() as u64)
                            .sum::<u64>(),
                    ),
                    SelectionDraws::Canopy(draw) => (1, u64::from(draw.resident.index_count)),
                })
                .fold((0, 0), |(count, indices), (added_count, added_indices)| {
                    (count + added_count, indices + added_indices)
                });
            let canopy_draws = self
                .selections
                .values()
                .filter(|s| {
                    matches!(s.draws, SelectionDraws::Canopy(_)) && s.issued.load(Ordering::Acquire)
                })
                .count();
            tracing::debug!(
                frame,
                ?view,
                queued_sources_excluded = self.covered.len(),
                phase_items_queued = self.selections.len(),
                phase_items_issued = receipts.len(),
                phase_draws = counts.map_or(0, |counts| counts.draws),
                raw_pass_accesses = counts.map_or(0, |counts| counts.raw_accesses),
                omitted_stock_indices = omitted_indices,
                physical_proxy_draws = draws,
                proxy_indices = indices,
                canopy_draws,
                "queued directional forest physical cut"
            );
        }
        (!receipts.is_empty()).then_some(move || {
            for receipt in receipts {
                receipt.record(frame);
            }
        })
    }
}

/// The frame's sealed per-view HLOD draws and the stock entity pairs they own.
#[derive(Resource, Default)]
pub struct QueuedDirectionalForest(EntityHashMap<View>, EntityHashMap<RegionalView>);

impl QueuedDirectionalForest {
    pub(crate) fn committed(&self, view: Entity, frame: u32) -> Option<&View> {
        self.0
            .get(&view)
            .filter(|plan| plan.ownership.frame == frame && plan.ownership.committed)
    }

    pub(crate) fn committed_regional(&self, view: Entity, frame: u32) -> Option<&RegionalView> {
        self.1
            .get(&view)
            .filter(|plan| plan.submission.frame == frame && plan.committed)
    }

    pub(crate) fn commit(
        &mut self, view: Entity, frame: u32, available: bool,
    ) -> (Option<&View>, Option<&mut RegionalView>) {
        let legacy = self.0.get_mut(&view).and_then(|plan| {
            plan.ownership.commit(frame, available).then_some(&*plan)
        });
        let regional = self.1.get_mut(&view).and_then(|plan| {
            plan.committed = plan.submission.frame == frame && available;
            plan.committed.then_some(plan)
        });
        (legacy, regional)
    }

    pub(crate) fn prepare(
        world: &mut World,
        mut observations: Local<std::cell::RefCell<CostObservations>>,
    ) {
        let started =
            tracing::enabled!(target: "bevy_pbr::directional_work", tracing::Level::DEBUG)
                .then(std::time::Instant::now);
        let mut regional_work = std::time::Duration::ZERO;
        let mut legacy_work = std::time::Duration::ZERO;
        let mut queued = world.remove_resource::<Self>().unwrap_or_default();
        let pinned = world.remove_resource::<PinnedRegionalCanopies>().unwrap_or_default();
        let previous = std::mem::take(&mut queued.0);
        queued.1.clear();
        let mut canopy_geometry = world.remove_resource::<ForestCanopyGeometry>();
        let mut views = world.query_filtered::<Entity, (
            With<DirectionalShadowLayer>,
            With<NoIndirectDrawing>,
            Without<TemporalJitter>,
            Without<MotionVectorPrepass>,
            Without<OcclusionCulling>,
        )>();
        let mut retained_eyes =
            world.query_filtered::<&MainEntity, With<crate::PlanarDepthRetention>>();
        let retained_eyes: MainEntityHashSet = retained_eyes.iter(world).copied().collect();
        let cuts = world.resource::<ForestDirectionalCuts>();
        let trace_c3 = !cuts.regional.is_empty()
            && tracing::enabled!(target: C3_GATE_TRACE, tracing::Level::TRACE);
        let mut matched_c3 = false;
        if let Some(geometry) = canopy_geometry.as_mut() {
            geometry.begin(
                world,
                cuts.canopies
                    .iter()
                    .map(ForestDirectionalCanopyOffer::fingerprint)
                    .chain(cuts.regional.iter().map(|offer| offer.mesh.fingerprint)),
                cuts.regional.is_empty(),
            );
        }
        if (!cuts.offers.is_empty()
            || !cuts.canopies.is_empty()
            || !cuts.regional.is_empty()
            || !cuts.retained_losses.is_empty()
            || !pinned.0.is_empty())
            && world
                .get_resource::<ForestDirectionalOrder>()
                .is_none_or(|order| *order == ForestDirectionalOrder::Suffix)
        {
            for entity in views.iter(world) {
                let Some(stamp) = ShadowOverlayView::current(world, entity) else {
                    continue;
                };
                if stamp
                    .retained
                    .auxiliary_entity
                    .is_some_and(|eye| retained_eyes.contains(&eye))
                    || world
                        .get_resource::<crate::ShadowMaskBypass>()
                        .is_some_and(|b| b.view == Some(stamp.retained))
                    || world
                        .get_resource::<crate::ShadowLayerDrawProbe>()
                        .is_some_and(|p| p.observes(&stamp))
                    || world
                        .get::<MipBias>(entity)
                        .is_some_and(|bias| bias.0 != 0.)
                {
                    continue;
                }
                let regional_started = started.map(|_| std::time::Instant::now());
                let mut regional = canopy_geometry.as_mut().and_then(|geometry| {
                    let handoff = stamp.retained.auxiliary_entity
                        .filter(|_| stamp.retained.subview_index == 3)
                        .and_then(|eye| pinned.0.get(&DirectionalShadowView {
                            camera: eye.id(),
                            light: stamp.retained.main_entity.id(),
                        }));
                    let trace_gate = trace_c3 && (handoff.is_some()
                        || cuts.regional_for(stamp.retained, stamp.clip_from_world).next().is_some());
                    matched_c3 |= trace_gate;
                    RegionalView::prepare(world, cuts, &stamp, geometry, handoff, trace_gate)
                });
                if let Some(regional_started) = regional_started {
                    regional_work += regional_started.elapsed();
                }
                let late = world.contains_resource::<LateDirectionalShadowRefinement>()
                    && world
                        .get_resource::<StaticMeshShadowLods>()
                        .is_some_and(|lods| lods.primary_current(stamp.view, stamp.frame));
                let legacy_started = started.map(|_| std::time::Instant::now());
                observations.get_mut().clear();
                let cost_inputs = CostInputs::new(world, &stamp, CostRoute::Queue, &observations);
                if let Some(inputs) = &cost_inputs {
                    cuts.observe_retained_losses(inputs, stamp.retained, !late, None);
                }
                if let Some(view) = Self::prepare_view(
                    world,
                    cuts,
                    &stamp,
                    canopy_geometry.as_mut(),
                    previous.get(&entity),
                    regional.as_mut(),
                    cost_inputs.as_ref(),
                ) {
                    queued.0.insert(entity, view);
                }
                if let Some(legacy_started) = legacy_started {
                    legacy_work += legacy_started.elapsed();
                }
                if let Some(regional) = regional {
                    queued.1.insert(entity, regional);
                }
            }
        }
        if trace_c3 && !matched_c3 {
            tracing::trace!(target: C3_GATE_TRACE, frame = world.resource::<FrameCount>().0,
                offers = cuts.regional.len(), geometry = canopy_geometry.is_some(),
                "C3 canopy offers have no matching render view");
        }
        drop(previous);
        if let Some(geometry) = canopy_geometry {
            world.insert_resource(geometry);
        }
        if let Some(started) = started {
            tracing::debug!(target: "bevy_pbr::directional_work", frame = world.resource::<FrameCount>().0,
                regional_us = regional_work.as_micros() as u64, legacy_us = legacy_work.as_micros() as u64,
                total_us = started.elapsed().as_micros() as u64, "prepare directional forest queue");
        }
        world.insert_resource(queued);
    }

    fn prepare_view(
        world: &World,
        cuts: &ForestDirectionalCuts,
        stamp: &ShadowOverlayView,
        canopy_geometry: Option<&mut ForestCanopyGeometry>,
        previous: Option<&View>,
        regional: Option<&mut RegionalView>,
        cost_inputs: Option<&CostInputs<'_>>,
    ) -> Option<View> {
        let mut offers = cuts
            .offers_for(stamp.retained, stamp.clip_from_world)
            .peekable();
        let mut canopies = cuts
            .canopies_for(stamp.retained, stamp.clip_from_world)
            .peekable();
        if offers.peek().is_none() && canopies.peek().is_none() {
            return None;
        }
        let prepass_bindings = world.get_resource::<PrepassViewBindGroup>()?;
        if prepass_bindings.no_motion_frame != Some(stamp.frame) {
            return None;
        }
        let view_offset = world.get::<ViewUniformOffset>(stamp.view)?.offset;
        let view_group = prepass_bindings.no_motion_vectors.as_ref()?;
        let lods = world.get_resource::<StaticMeshShadowLods>();
        if lods.is_some_and(|lods| lods.primary_current(stamp.view, stamp.frame))
            && world.contains_resource::<LateDirectionalShadowRefinement>()
        {
            return None;
        }
        let LightEntity::Directional { light_entity, .. } = world.get::<LightEntity>(stamp.view)?
        else {
            return None;
        };
        let (_, visibility) = world
            .get::<RenderShadowMapVisibleEntities>(*light_entity)?
            .subviews
            .get(&stamp.retained)?;
        let visible = visibility.get::<Mesh3d>()?;
        let layers = world.get::<RenderLayers>(stamp.view)?;
        let specialized = world
            .get_resource::<SpecializedShadowMaterialPipelineCache>()?
            .get(&stamp.retained)?;
        let inputs = StockShadowQueue::from_world(world)?;
        let commands = StockCommands::get(world)?;
        let command = world
            .get_resource::<DrawFunctions<Shadow>>()?
            .read()
            .get_id::<DrawQueuedDirectionalForest>()?;
        let meshes: &RenderAssets<RenderMesh> = world.get_resource()?;
        let models: &StaticMeshInstanceBuffers = world.get_resource()?;
        let pipelines: &PipelineCache = world.get_resource()?;
        let paired = world.get_resource::<PairedShadowCards>();
        let compact = world.get_resource::<crate::CompactShadowGeometry>();
        let ready_opaque_indices =
            |main: MainEntity,
             source: OpaqueShadowSource,
             batch: &crate::ShadowBatchSetKey,
             material: &PreparedMaterial| {
                if paired.is_some_and(|cards| cards.may_own_at_draw(stamp.retained, source.mesh)) {
                    return None;
                }
                let (target, local_error, scale) = lods?.resolved_opaque_caster(
                    stamp.view,
                    main,
                    source.mesh,
                    source.material.untyped(),
                    models,
                )?;
                compact?.ready_opaque_caster_indices(
                    stamp.view,
                    target,
                    meshes.get(target)?,
                    batch,
                    material,
                    pipelines,
                    (local_error, scale),
                )
            };
        let allocators: &MaterialBindGroupAllocators = world.get_resource()?;
        let prepass = world
            .get_resource::<PrepassPipeline>()?
            .default_prepass_shader
            .id();
        let empty = &prepass_bindings.empty_bind_group;
        let mut covered = CoveredShadowCasters::default();
        let mut selections = MainEntityHashMap::default();
        let mut refused = Vec::new();
        let mut unprofitable = Vec::new();
        let mut remaining = cuts.max_source_draws;
        let mut accepted: Vec<&ForestDirectionalCanopyOffer> = Vec::new();
        let mut canopy_admission = CanopyAdmission::default();
        let fragment_probe = world
            .get_resource::<crate::ShadowFragmentProbe>()
            .is_some_and(|probe| probe.matches(stamp));
        let independent = regional.is_some();
        let mut scratch_groups = None;
        let regional_groups = if let Some(view) = regional.filter(|_| !fragment_probe && offers.peek().is_some()) {
            #[cfg(feature = "trace")]
            let _span = tracing::info_span!("regional_canopy.legacy_overlap").entered();
            let coverage = world.resource::<RegionalShadowQueueCoverage>();
            if let Some(groups) = coverage.matching_groups(stamp.retained, view.rosters()) {
                Some(groups)
            } else {
                let mut groups = MainEntityHashMap::default();
                for main in view.rosters().flat_map(|(_, members)| members.iter().copied().map(MainEntity::from)) {
                    *groups.entry(main).or_insert(0) += 1;
                }
                tracing::debug!(frame = stamp.frame, sources = groups.len(),
                    "independent regional legacy overlap rebuilt");
                // For a new cut the same map can establish stock exclusions
                // once the queue has committed this exact plan.
                if coverage.has_coverage(stamp.retained) {
                    Some(&*scratch_groups.insert(groups))
                } else {
                    Some(&*view.initial_groups.insert(groups))
                }
            }
        } else {
            None
        };
        if !independent
            && canopies.peek().is_some()
            && !fragment_probe
            && let Some(owner) = canopy_geometry
            && let Some(projection) = canopy::CanopyProjection::current(world, stamp)
            && let Some((pipeline_id, pipeline)) = owner.pipeline(world)
            && let Some(device) = world.get_resource::<RenderDevice>()
        {
            let images = world.resource::<RenderAssets<GpuImage>>();
            for offer in canopies {
                canopy_admission.offered += 1;
                let canopy = &offer.canopy;
                if !canopy.eligible(projection) {
                    canopy_admission.outside_quality += 1;
                    continue;
                }
                if !canopy.visible_source_support(|render, main| {
                    visible.entity_pair_is_visible(render, main)
                }) {
                    canopy_admission.no_source_support += 1;
                    continue;
                }
                if accepted.iter().any(|prior| prior.overlaps(offer)) {
                    canopy_admission.conflicting_canopies += 1;
                    continue;
                }
                let Some(uses_white_placeholder) =
                    canopy.materials_current(layers, inputs.materials, images, allocators)
                else {
                    canopy_admission.waiting_mask_binding += 1;
                    continue;
                };
                let Some(resident) = owner.resident(device, canopy) else {
                    canopy_admission.waiting_geometry += 1;
                    continue;
                };
                // The prepared position stream and the complete page roster
                // share one transaction. The phase carrier uses only the
                // view binding and is independent of the source's mesh bin.
                let member = &canopy.sources[0].members[0];
                selections.insert(
                    member.main,
                    Selection {
                        carrier: (member.render, member.main),
                        batch: crate::ShadowBatchSetKey {
                            pipeline: pipeline_id,
                            draw_function: command,
                            material_bind_group_index: None,
                            slabs: Default::default(),
                        },
                        bin: ShadowBinKey {
                            asset_id: member.source.mesh.untyped(),
                        },
                        draws: SelectionDraws::Canopy(CanopyDraw {
                            #[cfg(feature = "render-debug")]
                            fingerprint: offer.fingerprint(),
                            pipeline_id,
                            pipeline: pipeline.clone(),
                            resident,
                        }),
                        stock_indices: 0,
                        receipt: canopy.receipt.clone(),
                        issued: AtomicBool::new(false),
                    },
                );
                accepted.push(offer);
                canopy_admission.admitted += 1;
                canopy_admission.white_placeholder_admitted += usize::from(uses_white_placeholder);
            }
            tracing::debug!(frame = stamp.frame, view = ?stamp.view, ?projection, ?canopy_admission,
                "directional canopy admission");
        }
        let canopies: Vec<_> = accepted
            .into_iter()
            .map(|offer| offer.canopy.clone())
            .collect();
        let same_canopies = previous.filter(|prior| {
            prior.canopies.len() == canopies.len()
                && prior
                    .canopies
                    .iter()
                    .zip(&canopies)
                    .all(|(old, new)| Arc::ptr_eq(old, new))
        });
        let canopy_covered = same_canopies.map_or_else(
            || {
                Arc::new(
                    canopies
                        .iter()
                        .flat_map(|canopy| {
                            canopy.covered.iter().map(|(&main, &render)| (main, render))
                        })
                        .collect(),
                )
            },
            |prior| prior.canopy_covered.clone(),
        );
        for offer in offers.filter(|_| !fragment_probe) {
            for choice in core::iter::once(&offer.primary).chain(offer.standby.iter()) {
                let report_rejection = |reason, source: Option<MainEntity>| {
                    tracing::debug!(target: "mundus_forest_directional_admission",
                        frame = stamp.frame, view = ?stamp.view, receipt = ?Arc::as_ptr(&choice.receipt),
                        source = ?source, reason, "directional forest render admission skipped");
                };
                if (!canopy_covered.is_empty() || regional_groups.is_some())
                    && choice.groups.iter().any(|group| {
                        group
                            .sources
                            .iter()
                            .any(|member| canopy_covered.contains_key(&member.main)
                                || regional_groups.is_some_and(|groups| groups.contains_key(&member.main)))
                    })
                {
                    report_rejection("canopy_overlap", None);
                    continue;
                }
                let retained = cost_inputs.and_then(|inputs| {
                    choice
                        .receipt
                        .retained_cost(inputs, CostRoute::Queue, choice)
                });
                if let Some(cohort) = retained.as_ref().and_then(|cached| cached.cohort) {
                    unprofitable.push((choice.receipt.clone(), cohort));
                    continue;
                }
                let checks = choice.groups.iter().map(|g| g.sources.len()).sum::<usize>();
                if checks > remaining {
                    report_rejection("source_budget", None);
                    continue;
                }
                remaining -= checks;
                let mut failed = Some(("render_binding", None));
                let candidate = (|| {
                    let mut sources = CoveredShadowCasters::default();
                    let mut draws = Vec::new();
                    let mut carrier = None;
                    let mut stock_indices = 0u64;
                    let mut proxy_indices = 0u64;
                    let mut cohorts = choice.cohort_ends.iter().copied().enumerate().peekable();
                    let mut cohort_start = DrawCost::default();
                    let mut losing = LosingCohort::default();
                    let mut probe = retained.is_none().then(CostProbe::default);
                    if choice.cohort_ends.last() != Some(&choice.groups.len()) {
                        return None;
                    }
                    for (part, group) in choice.groups.iter().enumerate() {
                        let first = group.models.first()?;
                        let material = inputs.materials.get(first.source.material.untyped())?;
                        if !material.properties.shadows_enabled {
                            return None;
                        }
                        match first.alpha {
                            ForestDirectionalAlpha::Opaque
                                if material.properties.alpha_mode == AlphaMode::Opaque => {}
                            ForestDirectionalAlpha::Mask {
                                image,
                                texture,
                                cutoff_bits,
                            } => {
                                let mask = material.standard_shadow_mask()?;
                                let gpu =
                                    world.get_resource::<RenderAssets<GpuImage>>()?.get(image)?;
                                if mask.image != image
                                    || mask.cutoff_bits != cutoff_bits
                                    || gpu.texture.id() != texture
                                    || material.standard_base_color_binding(allocators)?
                                        != (gpu.texture_view.id(), gpu.sampler.id())
                                {
                                    return None;
                                }
                            }
                            _ => return None,
                        }
                        let mut bindings = Vec::new();
                        for member in &group.sources {
                            if covered.contains_key(&member.main)
                                || sources.insert(member.main, member.render).is_some()
                            {
                                failed = Some(("ordinary_overlap", Some(member.main)));
                                return None;
                            }
                            if !visible.entity_pair_is_visible(member.render, member.main) {
                                failed = Some(("physical_visibility", Some(member.main)));
                                return None;
                            }
                            if models.direct_shadow_source_with_poses(
                                    member.main,
                                    member.poses.as_ref()?,
                                )? != member.source
                                || inputs.material_instances.mesh_material(member.main)?
                                    != member.source.material.untyped()
                            {
                                return None;
                            }
                            let StockShadowQueueResult::Ready(
                                mut batch,
                                bin,
                                _,
                                BinnedRenderPhaseType::UnbatchableMesh,
                            ) = inputs.classify(member.main, specialized, layers)
                            else {
                                return None;
                            };
                            if bin.asset_id != member.source.mesh.untyped() {
                                return None;
                            }
                            // Only compare against a current asset LOD map. A later per-view selector
                            // retains the ordinary phase until it can publish its choices before Queue.
                            let effective = match lods {
                                Some(lods) => {
                                    let ordinary = lods.queue_candidate(
                                        stamp.view,
                                        stamp.frame,
                                        member.source.mesh,
                                    )?;
                                    let material = member.source.material.untyped();
                                    if inputs.materials.get(material)?.properties.alpha_mode
                                        == AlphaMode::Opaque
                                    {
                                        lods.opaque_replacement(
                                            stamp.view,
                                            member.main,
                                            member.source.mesh,
                                            material,
                                            models,
                                            meshes,
                                            inputs.allocator,
                                        )
                                        .map_or(ordinary, |geometry| geometry.id)
                                    } else {
                                        ordinary
                                    }
                                }
                                None => member.source.mesh,
                            };
                            let mesh = meshes.get(effective)?;
                            let RenderMeshBufferInfo::Indexed { count, .. } = mesh.buffer_info
                            else {
                                return None;
                            };
                            if retained.as_ref().is_some_and(|cached| {
                                !cached.matches_stock(member.main, effective, batch.pipeline)
                            }) {
                                choice.receipt.clear_comparison();
                                failed = None;
                                return None;
                            }
                            if let Some(probe) = &mut probe {
                                probe.stock(member.main, member.source, effective, batch.pipeline);
                                let count = match first.alpha {
                                    ForestDirectionalAlpha::Opaque => compact
                                        .and_then(|owner| {
                                            owner.ready_generated_indices(
                                                stamp.view,
                                                effective,
                                                mesh,
                                                member.main,
                                                &batch,
                                                models,
                                                material,
                                                pipelines,
                                                lods,
                                            )
                                        })
                                        .map_or(count, |alternate| alternate.min(count)),
                                    ForestDirectionalAlpha::Mask { .. } => {
                                        if let Some(cards) = paired.filter(|cards| {
                                            cards.may_own_at_draw(stamp.retained, effective)
                                        }) {
                                            cards.category_c2_stock_index_floor(
                                                stamp.retained,
                                                effective,
                                                count,
                                            )?
                                        } else {
                                            ready_opaque_indices(
                                                member.main,
                                                member.source,
                                                &batch,
                                                material,
                                            )
                                            .map_or(count, |indices| indices.min(count))
                                        }
                                    }
                                };
                                stock_indices = stock_indices.checked_add(
                                    u64::from(count) * u64::from(member.source.members),
                                )?;
                            }
                            let desc = pipelines.get_render_pipeline_descriptor(batch.pipeline);
                            let binding = if batch.draw_function == commands.depth_only {
                                empty
                            } else if batch.draw_function == commands.material
                                && models.bound_material_slot(member.main)
                                    == Some(material.binding.slot)
                            {
                                inputs.material_instances.bind_group(
                                    member.main,
                                    inputs.materials,
                                    allocators,
                                )?
                            } else {
                                return None;
                            };
                            match first.alpha {
                                ForestDirectionalAlpha::Opaque
                                    if stock_rigid_depth_pipeline(desc, prepass)
                                        && desc.primitive.cull_mode == Some(Face::Back) => {}
                                ForestDirectionalAlpha::Mask { .. }
                                    if batch.draw_function == commands.material
                                        && batch.material_bind_group_index
                                            == Some(material.binding.group.0)
                                        && (matches!(
                                            allocators.get(&TypeId::of::<StandardMaterial>())?,
                                            MaterialBindGroupAllocator::Bindless(_)
                                        ) == desc
                                            .vertex
                                            .shader_defs
                                            .contains(&"BINDLESS".into()))
                                        && PairedShadowCards::stock_mask_pipeline(desc)
                                        && supported_shadow_raster(desc)
                                        && desc.primitive.cull_mode == Some(Face::Back)
                                        && crate::render::mesh::mask_vertex_offsets(mesh, desc)
                                            .is_some() => {}
                                _ => return None,
                            }
                            let pipeline = pipelines.get_render_pipeline(batch.pipeline)?;
                            if !bindings
                                .iter()
                                .any(|(id, m, _, _)| *id == batch.pipeline && *m == effective)
                            {
                                bindings.push((batch.pipeline, effective, pipeline, binding));
                            }
                            if carrier.is_none() {
                                batch.draw_function = command;
                                carrier = Some(((member.render, member.main), batch, bin));
                            }
                        }
                        for model in &group.models {
                            let (group_binding, instances) = models.opaque_packet_rows(
                                model.storage,
                                &model.poses,
                                model.source,
                            )?;
                            if instances.len() != model.canonical.row_count() as usize
                                || models.bound_material_slot(model.storage)
                                    != Some(material.binding.slot)
                            {
                                return None;
                            }
                            let geom = ShadowDrawGeometry::get(
                                model.source.mesh,
                                meshes,
                                inputs.allocator,
                            )?;
                            let (mesh, vertex, index) = geom.stock_indexed()?;
                            let RenderMeshBufferInfo::Indexed {
                                count,
                                index_format,
                            } = mesh.buffer_info
                            else {
                                return None;
                            };
                            let end = index.range.start.checked_add(count)?;
                            if count == 0
                                || !count.is_multiple_of(3)
                                || end > index.range.end
                                || vertex.range.len() < mesh.vertex_count as usize
                            {
                                return None;
                            }
                            let &(pipeline_id, _, pipeline, binding) =
                                bindings.iter().find(|(id, source, _, _)| {
                                    let desc = pipelines.get_render_pipeline_descriptor(*id);
                                    meshes.get(*source).is_some_and(|source| {
                                        crate::render::mesh::compatible_static_layout(source, mesh)
                                    }) && uses_cooked_positions(desc, &mesh.layout.0)
                                        && (matches!(model.alpha, ForestDirectionalAlpha::Opaque)
                                            || crate::render::mesh::mask_vertex_offsets(mesh, desc)
                                                .is_some())
                                })?;
                            if let Some(probe) = &mut probe {
                                probe.proxy(model.source.mesh);
                                proxy_indices = proxy_indices
                                    .checked_add(u64::from(count) * instances.len() as u64)?;
                            }
                            draws.push(Draw {
                                #[cfg(feature = "render-debug")]
                                mesh: model.source.mesh,
                                #[cfg(feature = "render-debug")]
                                storage: model.storage,
                                pipeline_id,
                                pipeline: pipeline.clone(),
                                model: group_binding,
                                material: binding.clone(),
                                vertex: vertex.buffer.clone(),
                                vertex_offset: u64::from(vertex.range.start)
                                    .checked_mul(mesh.layout.0.layout().array_stride)?,
                                index: index.buffer.clone(),
                                format: index_format,
                                indices: index.range.start..end,
                                instances,
                            });
                        }
                        if let Some((index, _)) = cohorts.next_if(|&(_, end)| end == part + 1) {
                            let cost = DrawCost {
                                stock_draws: sources.len(),
                                proxy_draws: draws.len(),
                                stock_indices,
                                proxy_indices,
                            };
                            losing.observe(index, cohort_start, cost);
                            cohort_start = cost;
                        }
                    }
                    if cohorts.next().is_some() {
                        return None;
                    }
                    let (pair, batch, bin) = carrier?;
                    let (cost, cohort) = if let Some(cached) = retained {
                        (cached.cost, cached.cohort)
                    } else {
                        let cost = cohort_start;
                        let cohort = losing.for_total(cost);
                        if let (Some(inputs), Some(probe)) = (cost_inputs, probe) {
                            choice.receipt.remember_cost(
                                inputs,
                                CostRoute::Queue,
                                choice,
                                probe,
                                cost,
                                cohort,
                            );
                        }
                        comparison::log_cost(stamp, &choice.receipt, cost, cohort);
                        (cost, cohort)
                    };
                    if !cost.profitable() {
                        failed = None;
                        if let Some(index) = cohort {
                            unprofitable.push((choice.receipt.clone(), index));
                        } else {
                            refused.push(choice.receipt.clone());
                        }
                        report_rejection("profitability", None);
                        return None;
                    }
                    Some((
                        sources,
                        Selection {
                            carrier: pair,
                            batch,
                            bin,
                            draws: SelectionDraws::Forest(draws),
                            stock_indices: cost.stock_indices,
                            receipt: choice.receipt.clone(),
                            issued: AtomicBool::new(false),
                        },
                    ))
                })();
                if let Some((sources, selection)) = candidate {
                    covered.extend(sources);
                    selections.insert(selection.carrier.1, selection);
                    break;
                }
                if let Some((reason, source)) = failed {
                    report_rejection(reason, source);
                    refused.push(choice.receipt.clone());
                }
            }
        }
        let physical_coverage = if covered.is_empty() {
            canopy_covered.clone()
        } else if let Some(prior) = same_canopies.filter(|prior| prior.ordinary_covered == covered)
        {
            prior.covered.clone()
        } else {
            let mut merged = covered.clone();
            merged.extend(canopy_covered.iter().map(|(&main, &render)| (main, render)));
            Arc::new(merged)
        };
        (!selections.is_empty() || !unprofitable.is_empty()).then(|| View {
            ownership: Ownership {
                frame: stamp.frame,
                committed: false,
                refused,
                unprofitable,
            },
            view_group: view_group.clone(),
            view_offset,
            empty_group: empty.clone(),
            covered: physical_coverage,
            ordinary_covered: covered,
            canopy_covered,
            canopies,
            selections,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregate_index_loss_only_names_a_losing_cohort() {
        let mut loss = LosingCohort::default();
        let profitable = DrawCost {
            stock_draws: 3,
            proxy_draws: 1,
            stock_indices: 100,
            proxy_indices: 80,
        };
        let total = DrawCost {
            stock_draws: 5,
            proxy_draws: 2,
            stock_indices: 108,
            proxy_indices: 140,
        };
        loss.observe(0, DrawCost::default(), profitable);
        loss.observe(1, profitable, total);
        assert_eq!(loss.for_total(total), Some(1));
        assert_eq!(loss.for_total(profitable), None);
    }

    #[test]
    fn aggregate_draw_loss_uses_the_draw_comparison() {
        let mut loss = LosingCohort::default();
        let first = DrawCost {
            stock_draws: 4,
            proxy_draws: 1,
            stock_indices: 80,
            proxy_indices: 100,
        };
        let total = DrawCost {
            stock_draws: 5,
            proxy_draws: 5,
            stock_indices: 310,
            proxy_indices: 200,
        };
        loss.observe(0, DrawCost::default(), first);
        loss.observe(1, first, total);
        assert_eq!(loss.for_total(total), Some(1));
    }

    #[test]
    fn only_current_hlod_ownership_reports_a_rejected_selection() {
        let receipt = Arc::new(ForestDirectionalReceipt::default());
        let comparison = Arc::new(ForestDirectionalReceipt::default());
        let mut owner = Ownership {
            frame: 17,
            committed: false,
            refused: vec![receipt.clone()],
            unprofitable: vec![(comparison.clone(), 3)],
        };
        assert!(!owner.commit(16, true));
        assert!(!owner.commit(17, false));
        assert_eq!(receipt.refusal_frame(), None);
        assert_eq!(comparison.unprofitable_cohort(), None);
        assert!(owner.commit(17, true));
        assert_eq!(receipt.refusal_frame(), Some(17));
        assert_eq!(comparison.unprofitable_cohort(), Some(3));
        assert_eq!(comparison.refusal_frame(), None);
    }
}

/// A regular non-mesh phase item owns its ready view binding and indexed ranges.
pub(crate) struct DrawQueuedDirectionalForest;
impl RenderCommand<Shadow> for DrawQueuedDirectionalForest {
    type Param = (SRes<QueuedDirectionalForest>, SRes<FrameCount>);
    type ViewQuery = Entity;
    type ItemQuery = ();

    fn render<'w>(
        item: &Shadow,
        view: Entity,
        _: Option<()>,
        (plans, frame): SystemParamItem<'w, '_, Self::Param>,
        pass: &mut TrackedRenderPass<'w>,
    ) -> RenderCommandResult {
        let Some(plan) = plans.into_inner().committed(view, frame.0) else {
            return RenderCommandResult::Skip;
        };
        let Some(selection) = plan
            .selections
            .get(&item.main_entity())
            .filter(|s| s.carrier.0 == item.entity())
        else {
            return RenderCommandResult::Skip;
        };
        pass.with_forest_proxy_draws(|pass| match &selection.draws {
            SelectionDraws::Canopy(draw) => {
                let resident = &draw.resident;
                pass.set_item_pipeline(draw.pipeline_id, &draw.pipeline);
                pass.set_bind_group(0, &plan.view_group, &[plan.view_offset]);
                pass.set_vertex_buffer(0, resident.buffer.slice(..resident.index_offset));
                pass.set_index_buffer(
                    resident.buffer.slice(resident.index_offset..),
                    IndexFormat::Uint32,
                );
                pass.draw_indexed(0..resident.index_count, 0, 0..1);
                #[cfg(feature = "render-debug")]
                if let Some(receipt) = pass.submitted_geometry() {
                    receipt.proxies.push(bevy_render::render_phase::SubmittedProxy {
                        owner: "directional_canopy",
                        fingerprint: draw.fingerprint,
                        indices: resident.index_count,
                        covered_sources: None,
                    });
                }
            }
            SelectionDraws::Forest(draws) => {
                for draw in draws {
                    pass.set_item_pipeline(draw.pipeline_id, &draw.pipeline);
                    pass.set_bind_group(0, &plan.view_group, &[plan.view_offset]);
                    pass.set_bind_group(1, &plan.empty_group, &[]);
                    pass.set_bind_group(2, &draw.model, &[]);
                    pass.set_bind_group(3, &draw.material, &[]);
                    pass.set_vertex_buffer(0, draw.vertex.slice(draw.vertex_offset..));
                    pass.set_index_buffer(draw.index.slice(..), draw.format);
                    pass.draw_indexed(draw.indices.clone(), 0, draw.instances.clone());
                    #[cfg(feature = "render-debug")]
                    if let Some(receipt) = pass.submitted_geometry() {
                        receipt.draws.push(bevy_render::render_phase::SubmittedMesh {
                            entity: draw.storage,
                            ownership: bevy_render::render_phase::GeometryOwnership::ProxyStorage,
                            source: draw.mesh,
                            emitted: draw.mesh,
                            owner: "forest_shadow_queue",
                            rows: draw.instances.clone(),
                            index_count: draw.indices.end - draw.indices.start,
                            vertex_count: 0,
                            generation: None,
                            lod: None,
                            group_bounds: None,
                            rigid_bounds_issue: None,
                        });
                    }
                }
            }
        });
        selection.issued.store(true, Ordering::Release);
        RenderCommandResult::Success
    }
}
