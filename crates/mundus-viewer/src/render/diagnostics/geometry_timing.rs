//! Correlate a capture with the existing raw recorder for the same queue submission.
use std::sync::{Arc, Mutex};

use bevy::render::{
    RenderApp,
    diagnostic::{DiagnosticsRecorder, RawGpuPassSpans, RenderDiagnosticsPlugin},
    renderer::{RenderGraph, RenderGraphSystems},
};
use serde_json::{Value, json};

use super::*;

pub(super) fn install(app: &mut App) {
    let own_recorder = !app.is_plugin_added::<RenderDiagnosticsPlugin>();
    if own_recorder {
        app.add_plugins(RenderDiagnosticsPlugin);
    }
    let render_app = app.sub_app_mut(RenderApp);
    if !render_app.world().contains_resource::<RawGpuPassSpans>() {
        crate::render::gpu_frame_timing::pass_rows::install_view_tags(render_app);
        render_app.insert_resource(RawGpuPassSpans::new(own_recorder));
    }
    render_app.add_systems(
        RenderGraph,
        correlate
            .after(RenderGraphSystems::Submit)
            .before(RenderGraphSystems::Finish),
    );
}

pub(super) struct Pending {
    callback: Option<Arc<Mutex<Option<Value>>>>,
    started: Instant,
    frame: u32,
    eye: Entity,
}

impl Pending {
    pub fn new(frame: u32, eye: Entity) -> Self {
        Self {
            callback: None,
            started: Instant::now(),
            frame,
            eye,
        }
    }

    pub fn ready(&self) -> bool {
        self.started.elapsed() >= Duration::from_secs(2)
            || self
                .callback
                .as_ref()
                .is_some_and(|callback| callback.lock().expect("timing receipt").is_some())
    }

    pub fn finish(self) -> Value {
        if let Some(callback) = self.callback
            && let Some(value) = callback.lock().expect("timing receipt").take()
        {
            return value;
        }
        json!({
            "status": "timestamp_readback_not_received",
            "render_frame": self.frame,
            "main_eye": self.eye.to_bits(),
            "spans": [],
        })
    }
}

fn correlate(
    mut exchange: ResMut<super::gpu::Exchange>,
    mut recorder: Option<ResMut<DiagnosticsRecorder>>,
) {
    let Some(timing) = exchange
        .in_flight
        .as_mut()
        .and_then(|frame| frame.timing.as_mut())
        .filter(|timing| timing.callback.is_none())
    else {
        return;
    };
    let frame = timing.frame;
    let eye = timing.eye.to_bits();
    let callback = Arc::new(Mutex::new(None));
    timing.callback = Some(callback.clone());
    if let Some(recorder) = recorder.as_deref_mut() {
        recorder.observe_submitted_gpu_spans(move |capture| {
            let spans = capture
                .spans
                .into_iter()
                .map(|span| {
                    json!({
                        "path": span.path,
                        "kind": span.kind,
                        "status": span.status,
                        "camera": span.view.map(|view| view.camera),
                        "begin": span.begin,
                        "end": span.end,
                    })
                })
                .collect::<Vec<_>>();
            *callback.lock().expect("timing receipt") = Some(json!({
                "status": capture.status,
                "omitted_spans": capture.omitted,
                "timestamp_period_ns": capture.period_ns,
                "render_frame": frame,
                "main_eye": eye,
                "spans": spans,
            }));
        });
    } else {
        *callback.lock().expect("timing receipt") = Some(json!({
            "status": "timestamp_recorder_unavailable",
            "render_frame": frame,
            "main_eye": eye,
            "spans": [],
        }));
    }
}
