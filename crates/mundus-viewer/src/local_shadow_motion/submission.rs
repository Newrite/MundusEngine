//! Opt-in observation of the ordinary local shadow phases and submitted GPU intervals.

use super::Route;
use bevy::{
    diagnostic::FrameCount,
    pbr::{LightEntity, Shadow, ShadowView},
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderSystems,
        diagnostic::{DiagnosticsRecorder, RawGpuPassSpans, RawGpuSpans, RenderDiagnosticsPlugin},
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
    pub prepared: Vec<Phase>,
    pub submitted: Vec<Interval>,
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
    /// Prepared membership in point blocker, spot blocker, dynamic caster order.
    pub queued: [bool; 3],
}

#[derive(Serialize)]
pub(super) struct Interval {
    pub pass: String,
    pub begin_tick: u64,
    pub end_tick: u64,
}

#[derive(Resource, Default)]
struct Capture {
    tag: Option<(u64, u32, Owners)>,
    start: Option<PendingSubmitBoundary>,
    before: Option<PendingSubmitBoundary>,
    prepared: Vec<Phase>,
    inbox: Inbox,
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
    route: Extract<Res<Route>>,
    frame: Extract<Res<FrameCount>>,
    mut capture: ResMut<Capture>,
    mut queue: ResMut<RenderQueue>,
    mut pending: ResMut<PendingCommandBuffers>,
) {
    capture.tag = route
        .observation()
        .map(|(request, owners)| (request, frame.0, owners));
    capture.start = capture
        .tag
        .map(|_| PendingSubmitBoundary::observe(&mut queue, &mut pending));
    capture.before = None;
    capture.prepared.clear();
}

fn observe(
    mut capture: ResMut<Capture>,
    views: Query<(Entity, &LightEntity, &ExtractedView, &ShadowView)>,
    phases: Res<ViewBinnedRenderPhases<Shadow>>,
) {
    let Some((_, _, owners)) = capture.tag else {
        return;
    };
    for (entity, kind, view, shadow) in &views {
        let light = view.retained_view_entity.main_entity.id();
        if !owners.lights.contains(&light) {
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
        capture.prepared.push(Phase {
            light: light.to_bits(),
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
    queue: Res<RenderQueue>,
    pending: Res<PendingCommandBuffers>,
) {
    if capture.tag.is_some() {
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
