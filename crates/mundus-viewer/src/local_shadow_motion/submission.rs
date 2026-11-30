//! Opt-in observation of the ordinary local shadow phases and submitted GPU intervals.

mod depth;

use super::{CompactWitness, MixedBuild, Route};
use crate::geometry::MeshStream;
use bevy::{
    diagnostic::FrameCount,
    pbr::{
        CompactShadowProductTier, LightEntity, LocalShadowGroupDraw, LocalShadowGroupDrawProbe,
        LocalShadowLayerAction, MixedLocalShadowSeeds, RenderMeshInstances, Shadow, ShadowView,
        StaticMeshInstanceBuffers, StockLocalDepth,
    },
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderSystems,
        batching::gpu_preprocessing::{GpuPreprocessingMode, GpuPreprocessingSupport},
        diagnostic::{DiagnosticsRecorder, RawGpuPassSpans, RawGpuSpans, RenderDiagnosticsPlugin},
        mesh::{RenderMesh, RenderMeshBufferInfo},
        render_asset::RenderAssets,
        render_phase::ViewBinnedRenderPhases,
        renderer::{
            PendingCommandBuffers, PendingSubmitBoundary, RenderContext, RenderGraph,
            RenderGraphSystems, RenderQueue,
        },
        sync_world::MainEntity,
        view::ExtractedView,
    },
};
use serde::Serialize;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

pub(super) type Inbox = Arc<Mutex<VecDeque<Submission>>>;

#[derive(Clone, Copy)]
pub(super) struct Owners {
    pub lights: [Entity; 2],
    pub casters: [Entity; 3],
    pub grouped: bool,
    pub control: Option<Entity>,
    pub(super) compact: Option<CompactWitness>,
    pub(super) generated: bool,
}

#[derive(Serialize)]
pub(super) struct Submission {
    pub request: u64,
    pub frame: u32,
    pub queue: Option<[u64; 2]>,
    pub queue_status: &'static str,
    pub timestamp_status: &'static str,
    pub timestamp_period_ns: f32,
    pub omitted_spans: usize,
    pub preprocessing: &'static str,
    pub groups: Option<[Option<GroupBacking>; 2]>,
    pub group_draws: Vec<GroupDraw>,
    pub prepared: Vec<Phase>,
    pub submitted: Vec<Interval>,
    pub subresolution: Vec<Interval>,
    pub mixed_build_spans: Vec<Interval>,
    pub depth_taps: Vec<depth::DepthTap>,
}

impl Submission {
    pub(super) fn complete(&self) -> bool {
        self.queue.is_some()
            && self.queue_status == "ok"
            && self.timestamp_status == "mapped"
            && self.timestamp_period_ns.is_finite()
            && self.timestamp_period_ns > 0.0
            && self.omitted_spans == 0
            && self.prepared.len() == 7
            && (0..6).all(|face| {
                self.prepared
                    .iter()
                    .any(|p| p.kind == "point" && p.face == face)
            })
            && self
                .prepared
                .iter()
                .any(|p| p.kind == "spot" && p.face == 0)
            && self.prepared.iter().all(|phase| {
                let Some(layer) = &phase.depth else {
                    return false;
                };
                if self
                    .depth_taps
                    .iter()
                    .filter(|tap| tap.point.is_none() && tap.valid(phase, layer))
                    .count()
                    != 1
                {
                    return false;
                }
                let mut spans = self.submitted.iter().filter(|span| span.pass == phase.pass);
                let mut subresolution = self
                    .subresolution
                    .iter()
                    .filter(|span| span.pass == phase.pass);
                if phase.requested_build
                    && !phase
                        .mixed
                        .as_ref()
                        .is_some_and(|m| m.built && m.producer_frame == self.frame)
                {
                    return false;
                }
                let build_spans = self
                    .mixed_build_spans
                    .iter()
                    .filter(|s| {
                        s.pass.strip_suffix("_mixed_static_build") == Some(&phase.pass)
                            && s.begin_tick > 0
                            && s.end_tick > s.begin_tick
                    })
                    .count();
                if build_spans != usize::from(phase.mixed.as_ref().is_some_and(|m| m.built)) {
                    return false;
                }
                if let Some(m) = &phase.mixed
                    && (layer.action != "raster"
                        || m.frame != self.frame
                        || m.texture != layer.texture
                        || m.layer != layer.layer
                        || m.seed_texture == 0
                        || m.seed_texture == m.texture
                        || m.seed_bytes
                            != u64::from(phase.viewport[2]) * u64::from(phase.viewport[3]) * 4
                        || m.groups == 0
                        || m.static_triangles == 0
                        || m.residual_draws == 0
                        || m.residual_items == 0
                        || !rect_in_view(m.restored_rect, phase.viewport)
                        || m.residual_rect
                            .is_some_and(|rect| !rect_in_view(rect, phase.viewport))
                        || m.built
                            && (m.producer_frame != self.frame
                                || m.restored_rect != phase.viewport
                                || m.groups as u64 != phase.direct_static.draws
                                || m.static_triangles != phase.direct_static.triangles)
                        || !m.built
                            && (m.producer_frame >= self.frame || phase.direct_static.draws != 0))
                {
                    return false;
                }
                if layer.texture == 0 || layer.frame != self.frame {
                    return false;
                }
                match layer.action {
                    "raster" => {
                        layer.producer_frame.is_none()
                            && match (spans.next(), subresolution.next()) {
                                (Some(span), None) => {
                                    span.begin_tick > 0
                                        && span.end_tick > span.begin_tick
                                        && spans.next().is_none()
                                }
                                (None, Some(span)) => {
                                    span.begin_tick > 0
                                        && span.end_tick == span.begin_tick
                                        && subresolution.next().is_none()
                                }
                                _ => false,
                            }
                    }
                    "retained" => {
                        spans.next().is_none()
                            && subresolution.next().is_none()
                            && layer.static_groups.is_some()
                            && layer.producer_frame.is_some_and(|origin| {
                                origin < self.frame
                                    && layer.content_frame.is_some_and(|first| first <= origin)
                            })
                            && phase.direct_static.draws == 0
                            && !phase.queued[2]
                            && !self.group_draws.iter().any(|draw| draw.view == phase.view)
                    }
                    _ => false,
                }
            })
            && self.mixed_build_spans.iter().all(|span| {
                span.end_tick > span.begin_tick
                    && span.begin_tick > 0
                    && self.prepared.iter().any(|phase| {
                        phase.mixed.as_ref().is_some_and(|m| m.built)
                            && span.pass.strip_suffix("_mixed_static_build")
                                == Some(phase.pass.as_str())
                    })
            })
            && self
                .submitted
                .iter()
                .chain(&self.subresolution)
                .all(|span| {
                    self.prepared
                        .iter()
                        .filter(|phase| phase.pass == span.pass)
                        .count()
                        == 1
                })
            && self.depth_taps.iter().all(|tap| {
                self.prepared
                    .iter()
                    .filter(|phase| {
                        phase
                            .depth
                            .as_ref()
                            .is_some_and(|depth| tap.valid(phase, depth))
                    })
                    .count()
                    == 1
            })
    }

    fn group_draw(
        &self,
        slot: usize,
        kind: &str,
        face: u32,
    ) -> Option<(&GroupBacking, &GroupDraw)> {
        let source = self.groups.as_ref()?[slot].as_ref()?;
        let phase = self
            .prepared
            .iter()
            .find(|phase| phase.kind == kind && phase.face == face && phase.queued[slot])?;
        self.group_draws
            .iter()
            .find(|draw| {
                draw.frame == self.frame
                    && draw.view == phase.view
                    && draw.group == source.group
                    && draw.mesh == source.mesh
                    && draw.instances == 2
                    && source.instances == 2
            })
            .map(|draw| (source, draw))
    }

    pub(super) fn has_compact_draw(&self, slot: usize, witness: CompactWitness) -> bool {
        let (kind, face) = [("point", 4), ("spot", 0)][slot];
        let expected = witness.shadows[slot];
        self.group_draw(slot, kind, face)
            .is_some_and(|(source, draw)| {
                source.source_elements == witness.source.elements
                    && source.compact_source.is_some_and(|source| {
                        source.tier == witness.source.tier
                            && source.full_target_resident == Some(false)
                    })
                    && draw.compact_tier == Some(expected.tier)
                    && draw.elements == expected.elements
            })
    }

    pub(super) fn has_generated_draws(&self, slot: usize, source_elements: u32) -> bool {
        let matches = |kind, face, generated| {
            self.group_draw(slot, kind, face)
                .is_some_and(|(source, draw)| {
                    source.source_elements == source_elements
                        && source
                            .compact_source
                            .is_some_and(|source| source.tier == 0 && source.authored_tiers == 1)
                        && draw.compact_generated == generated
                        && if generated {
                            draw.compact_tier.is_none()
                                && draw.elements > 0
                                && draw.elements < source_elements
                        } else {
                            matches!(draw.compact_tier, None | Some(0))
                                && draw.elements == source_elements
                        }
                })
        };
        if slot == 0 {
            matches("point", 4, true)
        } else {
            matches("spot", 0, false) && matches("point", 0, true)
        }
    }
}

#[derive(Serialize)]
pub(super) struct Phase {
    pub light: u64,
    pub kind: &'static str,
    pub face: u32,
    pub view: u64,
    pub pass: String,
    pub viewport: [u32; 4],
    pub world_from_view: [f32; 16],
    pub clip_from_view: [f32; 16],
    pub depth: Option<LayerDepth>,
    pub control_group: Option<u64>,
    pub direct_static: DirectStatic,
    pub stock_commands: Option<StockCommands>,
    pub mixed: Option<Mixed>,
    #[serde(skip)]
    requested_build: bool,
    /// Prepared membership in point blocker, spot blocker, dynamic caster order.
    pub queued: [bool; 3],
}

#[derive(Default, Clone, Copy, Serialize)]
pub(super) struct DirectStatic {
    draws: u64,
    triangles: u64,
}
#[derive(Clone, Copy, Serialize)]
pub(super) struct StockCommands {
    items: u64,
    draws: u64,
}
#[derive(Serialize)]
pub(super) struct Mixed {
    frame: u32,
    texture: u32,
    layer: u32,
    seed_texture: u32,
    seed_bytes: u64,
    producer_frame: u32,
    built: bool,
    groups: usize,
    static_triangles: u64,
    residual_items: u64,
    residual_draws: u64,
    restored_rect: [u32; 4],
    residual_rect: Option<[u32; 4]>,
    residual_bounds_cpu_ns: u64,
}

fn rect_in_view(rect: [u32; 4], view: [u32; 4]) -> bool {
    let [x, y, width, height] = rect;
    view[0] == 0
        && view[1] == 0
        && width > 0
        && height > 0
        && x.checked_add(width).is_some_and(|right| right <= view[2])
        && y.checked_add(height)
            .is_some_and(|bottom| bottom <= view[3])
}

#[derive(Serialize)]
pub(super) struct LayerDepth {
    frame: u32,
    texture: u32,
    layer: u32,
    action: &'static str,
    producer_frame: Option<u32>,
    content_frame: Option<u32>,
    static_groups: Option<usize>,
}

#[derive(Serialize)]
pub(super) struct Interval {
    pub pass: String,
    pub begin_tick: u64,
    pub end_tick: u64,
}

#[derive(Serialize)]
pub(super) struct GroupBacking {
    group: u64,
    mesh: String,
    source_elements: u32,
    instances: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    compact_source: Option<CompactSource>,
}

#[derive(Clone, Copy, Serialize)]
struct CompactSource {
    tier: usize,
    authored_tiers: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    full_target_resident: Option<bool>,
}

#[derive(Serialize)]
pub(super) struct GroupDraw {
    frame: u32,
    view: u64,
    group: u64,
    mesh: String,
    elements: u32,
    instances: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    compact_tier: Option<usize>,
    compact_generated: bool,
}

#[derive(Default)]
struct DrawLog {
    witness: Vec<LocalShadowGroupDraw>,
    groups: std::collections::HashMap<(u32, Entity), DirectStatic>,
    stock: std::collections::HashMap<(u32, Entity), StockCommands>,
}

#[derive(Resource, Default)]
struct Capture {
    tag: Option<(u64, u32, Owners)>,
    start: Option<PendingSubmitBoundary>,
    before: Option<PendingSubmitBoundary>,
    depth: Option<Arc<Mutex<FrameReadback>>>,
    points: [[f32; 3]; 2],
    prepared: Vec<Phase>,
    inbox: Inbox,
    groups: Option<[Option<GroupBacking>; 2]>,
    compact_sources: [Option<(AssetId<Mesh>, CompactSource)>; 2],
    preprocessing: &'static str,
    stationary_draw: Option<usize>,
    mixed_build: Option<MixedBuild>,
    group_draws: Arc<Mutex<DrawLog>>,
}

#[derive(Default)]
struct FrameReadback {
    submission: Option<Submission>,
    depth: Option<Vec<depth::DepthTap>>,
}

impl FrameReadback {
    fn publish(&mut self, inbox: &Inbox) {
        if self.submission.is_none() || self.depth.is_none() {
            return;
        }
        let mut sample = self.submission.take().unwrap();
        sample.depth_taps = self.depth.take().unwrap();
        let mut inbox = inbox.lock().unwrap();
        if inbox.len() == 32 {
            inbox.pop_front();
        }
        inbox.push_back(sample);
    }
}

/// A request stays observable across extracts until its asynchronous receiver readback arrives.
#[derive(Default)]
struct ColdRequest {
    id: Option<u64>,
    views: bevy::ecs::entity::EntityHashSet,
}

impl ColdRequest {
    fn first(&mut self, id: u64, view: Entity) -> bool {
        if self.id != Some(id) {
            self.id = Some(id);
            self.views.clear();
        }
        self.views.insert(view)
    }
}

pub(super) fn install(app: &mut App, inbox: Inbox) {
    let owns_recorder = !app.is_plugin_added::<RenderDiagnosticsPlugin>();
    if owns_recorder {
        app.add_plugins(RenderDiagnosticsPlugin);
    }
    app.sub_app_mut(RenderApp)
        .insert_resource(RawGpuPassSpans::new(owns_recorder))
        .insert_resource(Capture { inbox, ..default() })
        .add_systems(ExtractSchedule, latch)
        .add_systems(
            Render,
            observe
                .after(RenderSystems::Prepare)
                .before(RenderSystems::Render),
        )
        .add_systems(
            RenderGraph,
            (
                before_submit
                    .after(RenderGraphSystems::Render)
                    .before(RenderGraphSystems::Submit),
                submitted
                    .after(RenderGraphSystems::Submit)
                    .before(RenderGraphSystems::Finish),
            ),
        );
}

fn latch(
    mut commands: Commands,
    route: Extract<Res<Route>>,
    frame: Extract<Res<FrameCount>>,
    stream: Extract<Res<MeshStream>>,
    source_meshes: Extract<Query<&Mesh3d>>,
    mut capture: ResMut<Capture>,
    mut queue: ResMut<RenderQueue>,
    mut pending: ResMut<PendingCommandBuffers>,
) {
    capture.tag = route
        .observation()
        .map(|(request, owners)| (request, frame.0, owners));
    capture.stationary_draw = capture
        .tag
        .filter(|(_, _, owners)| owners.grouped)
        .and_then(|_| {
            super::STATIONARY_STAGES
                .iter()
                .position(|&name| name == route.fixture.steps[route.index].name)
        });
    capture.mixed_build = capture
        .tag
        .and_then(|_| route.fixture.steps[route.index].mixed_seed_build);
    capture.start = capture
        .tag
        .map(|_| PendingSubmitBoundary::observe(&mut queue, &mut pending));
    capture.depth = None;
    if capture.tag.is_some() {
        capture.points = route.fixture.steps[route.index].pair;
    }
    capture.before = None;
    capture.prepared.clear();
    capture.groups = None;
    capture.compact_sources = [None; 2];
    {
        let mut log = capture.group_draws.lock().unwrap();
        log.witness.clear();
        log.groups.clear();
        log.stock.clear();
    }
    if let Some((_, _, owners)) = capture.tag.filter(|(_, _, owners)| owners.grouped) {
        if owners.compact.is_some() || owners.generated {
            let mut resident = Vec::new();
            capture.compact_sources = std::array::from_fn(|slot| {
                let mesh = source_meshes.get(owners.casters[slot]).ok()?.id();
                let (asset, tier) = stream.caster_asset(mesh)?;
                let full_target_resident = if let Some(witness) = owners.compact {
                    stream.resident_shadow_levels(&asset.id, &mut resident)?;
                    Some(
                        resident
                            .iter()
                            .any(|&(level, _, _)| level == witness.shadows[slot].tier),
                    )
                } else {
                    None
                };
                Some((
                    mesh,
                    CompactSource {
                        tier,
                        authored_tiers: asset.lods.len(),
                        full_target_resident,
                    },
                ))
            });
        }
        let draws = capture.group_draws.clone();
        let passes = draws.clone();
        commands.insert_resource(LocalShadowGroupDrawProbe::observe_all(
            move |draw| {
                let mut log = draws.lock().unwrap();
                let total = log.groups.entry((draw.frame, draw.view)).or_default();
                total.draws += 1;
                total.triangles += u64::from(draw.elements / 3) * u64::from(draw.instances);
                if (owners.casters[..2].contains(&draw.group.id())
                    || owners.control == Some(draw.group.id()))
                    && log.witness.len() < 32
                {
                    log.witness.push(draw);
                }
            },
            move |frame, view, items, draws| {
                passes
                    .lock()
                    .unwrap()
                    .stock
                    .insert((frame, view), StockCommands { items, draws });
            },
        ));
    } else {
        commands.remove_resource::<LocalShadowGroupDrawProbe>();
    }
}

fn observe(
    mut capture: ResMut<Capture>,
    views: Query<(
        Entity,
        &LightEntity,
        &ExtractedView,
        &ShadowView,
        &StockLocalDepth,
    )>,
    phases: Res<ViewBinnedRenderPhases<Shadow>>,
    preprocess: Res<GpuPreprocessingSupport>,
    meshes: Res<RenderAssets<RenderMesh>>,
    mesh_instances: Res<RenderMeshInstances>,
    model_rows: Res<StaticMeshInstanceBuffers>,
    mixed: Option<Res<MixedLocalShadowSeeds>>,
    mut cold: Local<ColdRequest>,
) {
    let Some((request, _, owners)) = capture.tag else {
        return;
    };
    capture.preprocessing = match preprocess.max_supported_mode {
        GpuPreprocessingMode::None => "none",
        GpuPreprocessingMode::PreprocessingOnly => "preprocessing_only",
        GpuPreprocessingMode::Culling => "culling",
    };
    if owners.grouped {
        let compact_sources = capture.compact_sources;
        capture.groups = Some(std::array::from_fn(|i| {
            let entity = owners.casters[i];
            let main = MainEntity::from(entity);
            let mesh = mesh_instances.mesh_asset_id(main)?;
            let RenderMeshBufferInfo::Indexed { count, .. } = meshes.get(mesh)?.buffer_info else {
                return None;
            };
            Some(GroupBacking {
                group: entity.to_bits(),
                mesh: format!("{mesh:?}"),
                source_elements: count,
                instances: model_rows.instance_count(main, mesh)?,
                compact_source: compact_sources[i]
                    .filter(|&(observed, _)| observed == mesh)
                    .map(|(_, source)| source),
            })
        }));
    }
    for (entity, kind, view, shadow, depth) in &views {
        let light = view.retained_view_entity.main_entity.id();
        if !owners.lights.contains(&light) || view.retained_view_entity.auxiliary_entity.is_some() {
            continue;
        }
        let Some(phase) = phases.get(&view.retained_view_entity) else {
            continue;
        };
        let kind = match kind {
            LightEntity::Point { face_index, .. }
                if light == owners.lights[0]
                    && *face_index == view.retained_view_entity.subview_index as usize =>
            {
                "point"
            }
            LightEntity::Spot { .. } if light == owners.lights[1] => "spot",
            _ => continue,
        };
        // These existing two stationary witnesses require a new physical draw. The remaining
        // samples, including the returned poses, observe production retention without intervention.
        let face = view.retained_view_entity.subview_index;
        if matches!(
            (capture.stationary_draw, kind, face),
            (Some(0), "point", 4) | (Some(1), "spot", 0)
        ) || owners.generated
            && matches!((capture.stationary_draw, kind, face), (Some(1), "point", 0))
            || owners.control.is_some()
                && matches!((capture.stationary_draw, kind, face), (Some(0), "point", 5))
        {
            depth.request_raster();
        }
        let requested_build = capture
            .mixed_build
            .is_some_and(|request| request.matches(kind, face))
            && mixed.is_some();
        if requested_build
            && cold.first(request, entity)
            && let Some(mixed) = mixed.as_deref()
        {
            mixed.request_build(entity);
        }
        capture.prepared.push(Phase {
            direct_static: Default::default(),
            stock_commands: None,
            mixed: None,
            requested_build,
            light: light.to_bits(),
            depth: None,
            control_group: owners
                .control
                .filter(|e| phase.queued_batch(MainEntity::from(*e)).is_some())
                .map(Entity::to_bits),
            kind,
            face: view.retained_view_entity.subview_index,
            view: entity.to_bits(),
            pass: shadow.pass_name.clone(),
            viewport: view.viewport.to_array(),
            world_from_view: view.world_from_view.to_matrix().to_cols_array(),
            clip_from_view: view.clip_from_view.to_cols_array(),
            queued: owners
                .casters
                .map(|caster| phase.queued_batch(MainEntity::from(caster)).is_some()),
        });
    }
    capture
        .prepared
        .sort_unstable_by_key(|row| (row.kind, row.face));
}

fn before_submit(
    mut capture: ResMut<Capture>,
    layers: Query<(&StockLocalDepth, &ShadowView)>,
    seeds: Option<Res<MixedLocalShadowSeeds>>,
    queue: Res<RenderQueue>,
    pending: Res<PendingCommandBuffers>,
    mut sampler: Local<depth::Sampler>,
    mut context: RenderContext,
) {
    if let Some((_, frame, _)) = capture.tag {
        let shared = capture.group_draws.clone();
        let log = shared.lock().unwrap();
        for phase in &mut capture.prepared {
            let view = Entity::from_bits(phase.view);
            phase.direct_static = log.groups.get(&(frame, view)).copied().unwrap_or_default();
            phase.stock_commands = log.stock.get(&(frame, view)).copied();
            phase.mixed = seeds
                .as_ref()
                .and_then(|s| s.receipt(view, frame))
                .map(|r| Mixed {
                    frame: r.frame,
                    texture: std::num::NonZeroU32::from(r.texture).get(),
                    layer: r.layer,
                    producer_frame: r.producer_frame,
                    built: r.built,
                    groups: r.groups,
                    static_triangles: r.static_triangles,
                    seed_texture: std::num::NonZeroU32::from(r.seed_texture).get(),
                    seed_bytes: r.seed_bytes,
                    residual_items: r.residual_items,
                    residual_draws: r.residual_draws,
                    restored_rect: r.restored_rect,
                    residual_rect: r.residual_rect,
                    residual_bounds_cpu_ns: r.residual_bounds_cpu_ns,
                });
            phase.depth = layers
                .get(Entity::from_bits(phase.view))
                .ok()
                .and_then(|(layer, _)| layer.receipt(frame))
                .map(|receipt| LayerDepth {
                    frame: receipt.frame,
                    texture: std::num::NonZeroU32::from(receipt.texture).get(),
                    layer: receipt.layer,
                    action: match receipt.action {
                        LocalShadowLayerAction::Raster => "raster",
                        LocalShadowLayerAction::Retained => "retained",
                    },
                    producer_frame: receipt.producer_frame,
                    content_frame: receipt.content_frame,
                    static_groups: receipt.static_groups,
                });
        }
        drop(log);
        let readback = Arc::new(Mutex::new(FrameReadback::default()));
        capture.depth = Some(readback.clone());
        let inbox = capture.inbox.clone();
        depth::read(
            &mut sampler,
            &mut context,
            &capture.prepared,
            &layers,
            capture.points,
            move |taps| {
                let mut result = readback.lock().unwrap();
                result.depth = Some(taps);
                result.publish(&inbox);
            },
        );
        capture.before = PendingSubmitBoundary::snapshot(&queue, &pending);
    }
}

fn submitted(
    mut capture: ResMut<Capture>,
    mut recorder: ResMut<DiagnosticsRecorder>,
    queue: Res<RenderQueue>,
    pending: Res<PendingCommandBuffers>,
) {
    let Some((request, frame, _)) = capture.tag.take() else {
        return;
    };
    let Some(readback) = capture.depth.take() else {
        return;
    };
    let submit = PendingSubmitBoundary::submitted_batch(
        capture.start,
        capture.before,
        PendingSubmitBoundary::snapshot(&queue, &pending),
    );
    let prepared = std::mem::take(&mut capture.prepared);
    let preprocessing = std::mem::take(&mut capture.preprocessing);
    let groups = capture.groups.take();
    let group_draws = capture
        .group_draws
        .lock()
        .unwrap()
        .witness
        .drain(..)
        .filter_map(|row| {
            (row.frame == frame).then(|| GroupDraw {
                frame: row.frame,
                view: row.view.to_bits(),
                group: row.group.id().to_bits(),
                mesh: format!("{:?}", row.mesh),
                elements: row.elements,
                instances: row.instances,
                compact_tier: match row.compact_tier {
                    Some(CompactShadowProductTier::Authored(level)) => Some(level),
                    _ => None,
                },
                compact_generated: row.compact_tier == Some(CompactShadowProductTier::Generated),
            })
        })
        .collect();
    let inbox = capture.inbox.clone();
    recorder.observe_submitted_gpu_spans(move |spans| {
        let mut result = readback.lock().unwrap();
        let (submitted, subresolution) = local_intervals(&spans, &prepared, false);
        let (mixed_build_spans, _) = local_intervals(&spans, &prepared, true);
        result.submission = Some(Submission {
            request,
            frame,
            queue: submit.ok().map(|s| [s.queue_id, s.submitted]),
            queue_status: submit.err().unwrap_or("ok"),
            timestamp_status: spans.status,
            timestamp_period_ns: spans.period_ns,
            omitted_spans: spans.omitted,
            preprocessing,
            groups,
            group_draws,
            mixed_build_spans,
            prepared,
            submitted,
            subresolution,
            depth_taps: Vec::new(),
        });
        result.publish(&inbox);
    });
}

fn local_intervals(
    spans: &RawGpuSpans,
    prepared: &[Phase],
    build: bool,
) -> (Vec<Interval>, Vec<Interval>) {
    let mut measured = Vec::new();
    let mut subresolution = Vec::new();
    for span in &spans.spans {
        let Some(pass) = span.path.rsplit('/').next() else {
            continue;
        };
        let root = if build {
            let Some(root) = pass.strip_suffix("_mixed_static_build") else {
                continue;
            };
            root
        } else {
            pass
        };
        let (Some(begin_tick), Some(end_tick)) = (span.begin, span.end) else {
            continue;
        };
        if !prepared.iter().any(|phase| phase.pass == root) || span.kind != "render" {
            continue;
        }
        let destination = if span.status == "ok" && begin_tick > 0 && end_tick > begin_tick {
            &mut measured
        } else if !build
            && span.status == "invalid_ticks"
            && begin_tick > 0
            && end_tick == begin_tick
        {
            &mut subresolution
        } else {
            continue;
        };
        destination.push(Interval {
            pass: pass.to_owned(),
            begin_tick,
            end_tick,
        });
    }
    (measured, subresolution)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_extracts_force_each_prepared_view_once_per_receiver_request() {
        let mut world = World::new();
        let first = world.spawn_empty().id();
        let second = world.spawn_empty().id();
        let mut cold = ColdRequest::default();
        assert!(cold.first(7, first));
        assert!(cold.first(7, second));
        assert!(!cold.first(7, first));
        assert!(!cold.first(7, second));
        assert!(cold.first(8, first));
    }

    #[test]
    fn local_shadow_motion_requires_mapped_frame_and_one_valid_interval_per_view() {
        let prepared: Vec<_> = (0..7)
            .map(|view| Phase {
                light: 1,
                control_group: None,
                direct_static: Default::default(),
                stock_commands: None,
                mixed: None,
                requested_build: false,
                depth: Some(LayerDepth {
                    frame: 32,
                    texture: 1,
                    layer: view,
                    action: "raster",
                    producer_frame: None,
                    content_frame: None,
                    static_groups: None,
                }),
                kind: if view == 6 { "spot" } else { "point" },
                face: view % 6,
                view: u64::from(view),
                pass: format!("pass-{view}"),
                viewport: [0, 0, 1024, 1024],
                world_from_view: [0.; 16],
                clip_from_view: [0.; 16],
                queued: [false; 3],
            })
            .collect();
        let mut receipt = Submission {
            request: 1,
            frame: 32,
            queue: Some([1, 32]),
            queue_status: "ok",
            timestamp_status: "mapped",
            timestamp_period_ns: 1.,
            omitted_spans: 0,
            preprocessing: "culling",
            groups: None,
            group_draws: vec![],
            mixed_build_spans: vec![],
            subresolution: vec![],
            depth_taps: prepared
                .iter()
                .map(|phase| depth::DepthTap {
                    view: phase.view,
                    texture: 1,
                    layer: phase.face + if phase.kind == "spot" { 6 } else { 0 },
                    point: None,
                    pixel: [512; 2],
                    projected_depth: None,
                    taps: [0.; 9],
                })
                .collect(),
            submitted: prepared
                .iter()
                .map(|phase| Interval {
                    pass: phase.pass.clone(),
                    begin_tick: 1,
                    end_tick: 2,
                })
                .collect(),
            prepared,
        };
        assert!(receipt.complete());
        receipt.timestamp_status = "ok";
        assert!(
            !receipt.complete(),
            "ok is a per-span status, not a mapped-frame status"
        );
        receipt.timestamp_status = "mapped";
        receipt.queue = None;
        assert!(!receipt.complete());
        receipt.queue = Some([1, 32]);
        receipt.submitted[0].end_tick = 1;
        assert!(!receipt.complete());
        let flat = receipt.submitted.remove(0);
        receipt.subresolution.push(flat);
        assert!(receipt.complete());
        receipt.depth_taps[0].layer = 7;
        assert!(
            !receipt.complete(),
            "a flat timer cannot replace the physical depth evidence"
        );
        receipt.depth_taps[0].layer = 0;
        receipt.subresolution[0].begin_tick = 0;
        receipt.subresolution[0].end_tick = 0;
        assert!(
            !receipt.complete(),
            "unwritten query values are still invalid"
        );
        let flat = receipt.subresolution.pop().unwrap();
        receipt.submitted.insert(0, flat);
        receipt.submitted[0].begin_tick = 1;
        receipt.submitted[0].end_tick = 2;
        let removed = receipt.submitted.pop().unwrap();
        assert!(
            !receipt.complete(),
            "a missing interval by itself cannot authorize reuse"
        );
        let layer = receipt.prepared[6].depth.as_mut().unwrap();
        layer.action = "retained";
        layer.static_groups = Some(1);
        layer.producer_frame = Some(31);
        layer.content_frame = Some(30);
        assert!(receipt.complete());
        receipt.prepared[6].queued[2] = true;
        assert!(
            !receipt.complete(),
            "a dynamic caster disallows a retained receipt"
        );
        receipt.prepared[6].queued[2] = false;
        receipt.submitted.push(removed);
        assert!(
            !receipt.complete(),
            "a retained layer cannot also claim a submitted raster"
        );
        let phase = &mut receipt.prepared[6];
        let layer = phase.depth.as_mut().unwrap();
        layer.action = "raster";
        layer.producer_frame = None;
        layer.content_frame = None;
        layer.static_groups = None;
        phase.direct_static = DirectStatic {
            draws: 1,
            triangles: 48,
        };
        phase.requested_build = true;
        phase.mixed = Some(Mixed {
            frame: 32,
            texture: 1,
            layer: 6,
            seed_texture: 2,
            seed_bytes: 4 * 1024 * 1024,
            producer_frame: 32,
            built: true,
            groups: 1,
            static_triangles: 48,
            residual_items: 1,
            residual_draws: 1,
            restored_rect: [0, 0, 1024, 1024],
            residual_rect: Some([4, 8, 64, 99]),
            residual_bounds_cpu_ns: 550,
        });
        assert!(
            !receipt.complete(),
            "cold seed requires its own mapped GPU interval"
        );
        receipt.mixed_build_spans.push(Interval {
            pass: "pass-6_mixed_static_build".into(),
            begin_tick: 10,
            end_tick: 20,
        });
        assert!(receipt.complete());
        let phase = &mut receipt.prepared[6];
        phase.requested_build = false;
        let mixed = phase.mixed.as_mut().unwrap();
        mixed.built = false;
        mixed.producer_frame = 31;
        receipt.mixed_build_spans.clear();
        assert!(
            !receipt.complete(),
            "warm reuse cannot issue the covered group's draw"
        );
        receipt.prepared[6].direct_static = DirectStatic::default();
        assert!(receipt.complete());
    }

    #[test]
    fn local_span_extraction_preserves_only_equal_nonzero_render_ticks() {
        use bevy::render::diagnostic::RawGpuSpan;
        let make = |name: &str, begin, end, kind| RawGpuSpan {
            view: None,
            ordinal: 0,
            pending_owner: None,
            job_id: None,
            path: format!("shadow/{name}"),
            kind,
            begin,
            end,
            status: "invalid_ticks",
        };
        let mut phase = Phase {
            light: 1,
            kind: "point",
            face: 4,
            view: 2,
            pass: "target".into(),
            viewport: [0, 0, 1024, 1024],
            world_from_view: [0.; 16],
            clip_from_view: [0.; 16],
            depth: None,
            control_group: None,
            direct_static: Default::default(),
            stock_commands: None,
            mixed: None,
            requested_build: false,
            queued: [false; 3],
        };
        let spans = RawGpuSpans {
            status: "mapped",
            period_ns: 1.,
            omitted: 0,
            spans: vec![
                make("target", Some(2048), Some(2048), "render"),
                make("target", Some(0), Some(0), "render"),
                make("target", Some(2048), Some(1024), "render"),
                make("target", Some(2048), None, "render"),
                make("target", Some(2048), Some(2048), "encoder"),
                make("other", Some(2048), Some(2048), "render"),
            ],
        };
        let (positive, flat) = local_intervals(&spans, std::slice::from_ref(&phase), false);
        assert!(positive.is_empty());
        assert_eq!(flat.len(), 1);
        assert_eq!(flat[0].begin_tick, 2048);
        phase.pass = "target_mixed_static_build".into();
        let (_, flat) = local_intervals(&spans, &[phase], true);
        assert!(flat.is_empty());
    }
}
