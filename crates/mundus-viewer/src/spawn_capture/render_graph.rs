//! Opt-in timestamp receipt for the submission used by a normal spawn screenshot.
use std::sync::{Arc, Mutex};

use bevy::{
    app::AppExit,
    core_pipeline::{core_3d::Opaque3d, prepass::ViewPrepassTextures},
    diagnostic::FrameCount,
    prelude::*,
    render::{
        Extract, ExtractSchedule, RenderApp,
        diagnostic::{DiagnosticsRecorder, RawGpuPassSpans, RenderDiagnosticsPlugin},
        render_phase::ViewBinnedRenderPhases,
        renderer::{RenderGraph, RenderGraphSystems},
        sync_world::MainEntity,
        view::RetainedViewEntity,
    },
};

use super::{SpawnCapture, TIMEOUT};
use crate::render::MainEye;

#[derive(Clone, Resource, Default)]
pub(super) struct Observation {
    result: Arc<Mutex<Option<serde_json::Value>>>,
    requested: Option<u64>,
    diagnostic_installed: bool,
}

impl Observation {
    pub(super) fn await_screenshot(&mut self, mesh_frame: u64) {
        self.requested = Some(mesh_frame);
    }
}

#[derive(Resource, Default)]
struct Pending(Option<(u64, u32, Entity)>);

pub(super) fn install(app: &mut App) {
    let own_recorder = !app.is_plugin_added::<RenderDiagnosticsPlugin>();
    if own_recorder {
        app.add_plugins(RenderDiagnosticsPlugin);
    }
    #[cfg(feature = "render-debug")]
    let diagnostic_installed = app
        .world()
        .contains_resource::<crate::render::diagnostics::Diagnostics>();
    #[cfg(not(feature = "render-debug"))]
    let diagnostic_installed = false;
    let observation = Observation {
        diagnostic_installed,
        ..default()
    };
    app.insert_resource(observation.clone())
        .add_systems(Update, finish.after(super::request_capture));
    let render_app = app.sub_app_mut(RenderApp);
    if !render_app.world().contains_resource::<RawGpuPassSpans>() {
        crate::render::gpu_frame_timing::pass_rows::install_view_tags(render_app);
        render_app.insert_resource(RawGpuPassSpans::new(own_recorder));
    }
    render_app
        .insert_resource(observation)
        .init_resource::<Pending>()
        .add_systems(ExtractSchedule, latch)
        .add_systems(
            RenderGraph,
            observe_submission
                .after(RenderGraphSystems::Submit)
                .before(RenderGraphSystems::Finish),
        );
}

fn latch(
    capture: Extract<Res<SpawnCapture>>,
    frame: Extract<Res<FrameCount>>,
    view: Extract<Query<Entity, With<MainEye>>>,
    mut last: Local<Option<u64>>,
    mut pending: ResMut<Pending>,
) {
    pending.0 = None;
    if let Some(request) = capture.requested_frame()
        && *last != Some(request)
        && let Ok(camera) = view.single()
    {
        *last = Some(request);
        pending.0 = Some((request, frame.0, camera));
    }
}

fn observe_submission(
    mut pending: ResMut<Pending>,
    observation: Res<Observation>,
    mut recorder: ResMut<DiagnosticsRecorder>,
    prepasses: Query<(&MainEntity, Option<&ViewPrepassTextures>)>,
    opaque: Res<ViewBinnedRenderPhases<Opaque3d>>,
) {
    let Some((request, frame, camera)) = pending.0.take() else {
        return;
    };
    let placement_attachment = prepasses
        .iter()
        .find(|(owner, _)| owner.id() == camera)
        .and_then(|(_, textures)| textures)
        .is_some_and(|textures| textures.placement_id.is_some());
    let view = RetainedViewEntity::new(camera.into(), None, 0);
    let queues = opaque.get(&view).map(|phase| {
        serde_json::json!({
            "batchable": phase.batchable_meshes.len(),
            "unbatchable": phase.unbatchable_meshes.len(),
            "multidrawable": phase.multidrawable_meshes.len(),
            "external": phase.external_entities().count(),
        })
    });
    let result = observation.result.clone();
    let diagnostic_installed = observation.diagnostic_installed;
    recorder.observe_submitted_gpu_spans(move |capture| {
        let diagnostic_spans = capture
            .spans
            .iter()
            .filter(|span| span.path.contains("render_debug_readback"))
            .count();
        let passes = capture
            .spans
            .into_iter()
            .map(|span| {
                serde_json::json!({
                    "path": span.path,
                    "kind": span.kind,
                    "status": span.status,
                    "camera": span.view.map(|view| view.camera),
                    "begin": span.begin,
                    "end": span.end,
                })
            })
            .collect::<Vec<_>>();
        let mut result = result
            .lock()
            .expect("graph receipt lock is held only by its owners");
        *result = Some(serde_json::json!({
            "mesh_frame": request,
            "render_frame": frame,
            "main_eye": camera.to_bits(),
            "observed": capture.status,
            "omitted_spans": capture.omitted,
            "timestamp_period_ns": capture.period_ns,
            "placement_attachment": placement_attachment,
            "opaque_queues": queues,
            "diagnostic_installed": diagnostic_installed,
            "diagnostic_spans": diagnostic_spans,
            "spans": passes,
        }));
    });
}

fn finish(
    capture: Res<SpawnCapture>,
    mut observation: ResMut<Observation>,
    mut exit: MessageWriter<AppExit>,
) {
    let Some(request) = observation.requested else {
        return;
    };
    let mut result = observation
        .result
        .lock()
        .expect("graph receipt lock is held only by its owners");
    if result
        .as_ref()
        .is_some_and(|result| result["mesh_frame"].as_u64() == Some(request))
    {
        if let Some(result) = result.take() {
            println!("SPAWN_RENDER_GRAPH_RECEIPT {result}");
            exit.write(AppExit::Success);
        }
    } else if capture.started.elapsed() > TIMEOUT {
        error!("spawn render graph receipt expired");
        exit.write(AppExit::error());
    } else {
        return;
    }
    drop(result);
    observation.requested = None;
}
