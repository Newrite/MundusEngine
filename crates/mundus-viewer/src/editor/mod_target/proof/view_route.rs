//! Renders a bounded, ordinary headless Editor camera gesture and observes the Image output.
use std::sync::Mutex;

use bevy::{
    camera::NormalizedRenderTarget,
    diagnostic::FrameCount,
    input::{
        ButtonState,
        mouse::{MouseButtonInput, MouseMotion},
    },
    render::{
        Extract, ExtractSchedule, RenderApp,
        camera::ExtractedCamera,
        diagnostic::{DiagnosticsRecorder, RawGpuPassSpans, RenderDiagnosticsPlugin},
        renderer::{RenderGraph, RenderGraphSystems, RenderQueue},
        sync_world::MainEntity,
        view::{ExtractedView, ViewTarget},
    },
    window::{CursorMoved, WindowEvent},
};

use super::*;

pub(super) struct Motion {
    pub window: Entity,
    frames: u32,
    step: u32,
    yaw_pixels: f32,
}

impl Motion {
    pub(super) fn new(window: Entity, frames: u32, yaw_pixels: f32) -> Result<Self, String> {
        if !(2..=240).contains(&frames) || frames % 2 != 0 || !yaw_pixels.is_finite() {
            return Err("Expected an even number of 2 to 240 proof frames and finite yaw".into());
        }
        Ok(Self {
            window,
            frames,
            step: 0,
            yaw_pixels,
        })
    }

    pub(super) fn capture_step(&self, every: u32) -> Option<u32> {
        (self.step != 0 && self.step < self.frames && self.step.is_multiple_of(every))
            .then(|| self.step / every - 1)
    }

    pub(super) fn step(&mut self, commands: &mut Commands, viewport: URect) -> bool {
        if self.step >= self.frames {
            return true;
        }
        if self.yaw_pixels != 0. {
            let position = (viewport.min.as_vec2() + viewport.max.as_vec2()) / 2.;
            let state = |state| MouseButtonInput {
                window: self.window,
                button: MouseButton::Right,
                state,
            };
            let signed = if self.step < self.frames / 2 {
                self.yaw_pixels
            } else {
                -self.yaw_pixels
            };
            for event in [
                CursorMoved {
                    window: self.window,
                    position,
                    delta: None,
                }
                .into(),
                state(ButtonState::Pressed).into(),
                MouseMotion {
                    delta: Vec2::new(signed, 0.),
                }
                .into(),
                // Native right-look engages after logical pointer travel, then
                // uses the accumulated raw device delta for rotation.
                CursorMoved {
                    window: self.window,
                    position: position + Vec2::X * 8.,
                    delta: Some(Vec2::X * 8.),
                }
                .into(),
                state(ButtonState::Released).into(),
            ] {
                commands.write_message::<WindowEvent>(event);
            }
        }
        self.step += 1;
        false
    }
}

#[derive(Default)]
struct Rows {
    encoded: usize,
    completed: usize,
    timestamp_requested: usize,
    timestamp_replies: usize,
    app: Vec<Value>,
    render: Vec<Value>,
    gpu: Vec<Value>,
    timings: Vec<Value>,
}

#[derive(Resource, Clone)]
pub(super) struct Witness {
    start: Instant,
    phase: Option<Arc<str>>,
    timestamps: bool,
    rows: Arc<Mutex<Rows>>,
}

impl Witness {
    pub(super) fn begin(&mut self, name: String) {
        self.phase = Some(name.into());
    }
    pub(super) fn end(&mut self) {
        self.phase = None;
    }

    pub(super) fn update(&self, frame: u32, pilot: &Pilot) {
        self.rows.lock().expect("Editor measurement witness").app.push(json!({
            "phase": self.phase.as_deref(), "frame": frame, "us": self.start.elapsed().as_micros(), "pose": pilot.pose,
        }));
    }

    pub(super) fn finish(&self, directory: &Path) -> Result<bool, String> {
        let rows = self.rows.lock().expect("Editor measurement witness");
        if rows.encoded != rows.completed || rows.timestamp_requested != rows.timestamp_replies {
            return Ok(false);
        }
        if rows.render.is_empty() {
            return Err("No GPU Image frames were observed in the workbench route".into());
        }
        let report = json!({"app": rows.app, "render": rows.render, "gpu": rows.gpu, "timings": rows.timings});
        fs::write(
            directory.join("view-route.json"),
            serde_json::to_vec_pretty(&report).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        Ok(true)
    }
}

pub(super) fn install(app: &mut App) -> Result<(), String> {
    let timestamps = std::env::var_os("MUNDUS_VIEW_PROOF_TIMINGS").is_some();
    if timestamps && !app.is_plugin_added::<RenderDiagnosticsPlugin>() {
        app.add_plugins(RenderDiagnosticsPlugin);
    }
    let witness = Witness {
        start: Instant::now(),
        phase: None,
        timestamps,
        rows: default(),
    };
    app.insert_resource(witness);
    let render = app.sub_app_mut(RenderApp);
    if timestamps && !render.world().contains_resource::<RawGpuPassSpans>() {
        render.insert_resource(RawGpuPassSpans::new(true));
    }
    render.add_systems(ExtractSchedule, extract).add_systems(
        RenderGraph,
        observe
            .after(RenderGraphSystems::Submit)
            .before(RenderGraphSystems::Finish),
    );
    Ok(())
}

#[derive(Resource, Clone, Default)]
struct Extracted {
    witness: Option<Witness>,
    eye: Option<Entity>,
}

fn extract(
    mut commands: Commands,
    witness: Extract<Res<Witness>>,
    eye: Extract<Query<Entity, With<MainEye>>>,
) {
    commands.insert_resource(Extracted {
        witness: witness.phase.as_ref().map(|_| (**witness).clone()),
        eye: eye.single().ok(),
    });
}

fn observe(
    phase: Res<Extracted>,
    frame: Res<FrameCount>,
    queue: Res<RenderQueue>,
    views: Query<(&MainEntity, &ExtractedCamera, &ExtractedView, &ViewTarget)>,
    mut recorder: Option<ResMut<DiagnosticsRecorder>>,
) {
    let Some(witness) = &phase.witness else {
        return;
    };
    let Some((_, camera, view, target)) = views
        .iter()
        .find(|(entity, _, _, _)| Some(entity.id()) == phase.eye)
    else {
        return;
    };
    if !matches!(camera.target, Some(NormalizedRenderTarget::Image(_))) || !target.needs_present() {
        return;
    }
    let phase = witness.phase.clone().expect("active phase");
    let frame = frame.0;
    let start = witness.start;
    {
        let mut rows = witness.rows.lock().expect("Editor measurement witness");
        rows.encoded += 1;
        rows.render.push(json!({"phase": phase.as_ref(), "frame": frame, "us": start.elapsed().as_micros(),
            "main_eye": view.world_from_view.to_matrix().to_cols_array(), "viewport": view.viewport.to_array()}));
    }
    let rows = witness.rows.clone();
    let completion_phase = phase.clone();
    queue.on_submitted_work_done(move || {
        let mut rows = rows.lock().expect("Editor measurement witness");
        rows.completed += 1;
        rows.gpu.push(json!({"phase": completion_phase.as_ref(), "frame": frame, "us": start.elapsed().as_micros()}));
    });
    if witness.timestamps
        && let Some(recorder) = recorder.as_deref_mut()
    {
        let rows = witness.rows.clone();
        rows.lock()
            .expect("Editor measurement witness")
            .timestamp_requested += 1;
        recorder.observe_submitted_gpu_spans(move |capture| {
            let mut rows = rows.lock().expect("Editor measurement witness");
            rows.timestamp_replies += 1;
            let durations: Vec<_> = capture.spans.into_iter().map(|span| json!({
                "path": span.path, "kind": span.kind, "status": span.status,
                "camera": span.view.map(|view| view.camera), "begin": span.begin, "end": span.end,
            })).collect();
            rows.timings.push(
                json!({"phase": phase.as_ref(), "frame": frame, "period_ns": capture.period_ns,
                "status": capture.status, "omitted": capture.omitted, "spans": durations}),
            );
        });
    }
}
