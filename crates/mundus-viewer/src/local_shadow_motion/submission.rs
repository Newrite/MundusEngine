//! Opt-in observation of the ordinary local shadow phases and submitted GPU intervals.

use super::{CompactWitness, Route};
use crate::geometry::MeshStream;
use bevy::{
    diagnostic::FrameCount,
    pbr::{
        CompactShadowProductTier, LightEntity, LocalShadowGroupDraw, LocalShadowGroupDrawProbe,
        LocalShadowLayerAction, RenderMeshInstances, Shadow, ShadowView, StaticMeshInstanceBuffers,
        StockLocalDepth,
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
            PendingCommandBuffers, PendingSubmitBoundary, RenderGraph, RenderGraphSystems,
            RenderQueue,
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
                let mut spans = self.submitted.iter().filter(|span| span.pass == phase.pass);
                if layer.texture == 0 || layer.frame != self.frame {
                    return false;
                }
                match layer.action {
                    "raster" => {
                        layer.producer_frame.is_none()
                            && spans.next().is_some_and(|span| {
                                span.begin_tick > 0 && span.end_tick > span.begin_tick
                            })
                            && spans.next().is_none()
                    }
                    "retained" => {
                        spans.next().is_none()
                            && layer.static_groups.is_some()
                            && layer.producer_frame.is_some_and(|origin| {
                                origin < self.frame
                                    && layer.content_frame.is_some_and(|first| first <= origin)
                            })
                            && !phase.queued[2]
                            && !self.group_draws.iter().any(|draw| draw.view == phase.view)
                    }
                    _ => false,
                }
            })
            && self.submitted.iter().all(|span| {
                self.prepared
                    .iter()
                    .filter(|phase| phase.pass == span.pass)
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
    /// Prepared membership in point blocker, spot blocker, dynamic caster order.
    pub queued: [bool; 3],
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

#[derive(Resource, Default)]
struct Capture {
    tag: Option<(u64, u32, Owners)>,
    start: Option<PendingSubmitBoundary>,
    before: Option<PendingSubmitBoundary>,
    prepared: Vec<Phase>,
    inbox: Inbox,
    groups: Option<[Option<GroupBacking>; 2]>,
    compact_sources: [Option<(AssetId<Mesh>, CompactSource)>; 2],
    preprocessing: &'static str,
    stationary_draw: Option<usize>,
    group_draws: Arc<Mutex<Vec<LocalShadowGroupDraw>>>,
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
    capture.start = capture
        .tag
        .map(|_| PendingSubmitBoundary::observe(&mut queue, &mut pending));
    capture.before = None;
    capture.prepared.clear();
    capture.groups = None;
    capture.compact_sources = [None; 2];
    capture.group_draws.lock().unwrap().clear();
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
        commands.insert_resource(LocalShadowGroupDrawProbe::new(
            owners.casters[..2]
                .iter()
                .copied()
                .chain(owners.control)
                .map(MainEntity::from),
            move |draw| {
                let mut draws = draws.lock().unwrap();
                if draws.len() < 32 {
                    draws.push(draw);
                }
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
) {
    let Some((_, _, owners)) = capture.tag else {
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
        capture.prepared.push(Phase {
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
    layers: Query<&StockLocalDepth>,
    queue: Res<RenderQueue>,
    pending: Res<PendingCommandBuffers>,
) {
    if let Some((_, frame, _)) = capture.tag {
        for phase in &mut capture.prepared {
            phase.depth = layers
                .get(Entity::from_bits(phase.view))
                .ok()
                .and_then(|layer| layer.receipt(frame))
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
        let submitted = local_intervals(&spans, &prepared);
        let mut inbox = inbox.lock().unwrap();
        if inbox.len() == 32 {
            inbox.pop_front();
        }
        inbox.push_back(Submission {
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
            prepared,
            submitted,
        });
    });
}

fn local_intervals(spans: &RawGpuSpans, prepared: &[Phase]) -> Vec<Interval> {
    spans
        .spans
        .iter()
        .filter_map(|span| {
            let pass = span.path.rsplit('/').next()?;
            if span.status != "ok" || !prepared.iter().any(|phase| phase.pass == pass) {
                return None;
            }
            Some(Interval {
                pass: pass.to_owned(),
                begin_tick: span.begin?,
                end_tick: span.end?,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_shadow_motion_requires_mapped_frame_and_one_valid_interval_per_view() {
        let prepared: Vec<_> = (0..7)
            .map(|view| Phase {
                light: 1,
                control_group: None,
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
    }
}
