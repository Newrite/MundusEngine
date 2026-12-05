//! Opt-in packed scene witness. Each raw callback is attached after the actual queue submission.
use super::{
    DirectSunSegments, Scenes,
    proof::{Phase, ROUTE_TIMEOUT},
};
use crate::rtgi::{
    Runtime,
    timing::{Frame as GiFrame, Stage},
    view::Published,
};
use bevy::{
    prelude::*,
    render::{
        Extract, ExtractSchedule, Render, RenderApp, RenderSystems,
        diagnostic::{DiagnosticsRecorder, RawGpuPassSpans, RenderDiagnosticsPlugin},
        renderer::{
            PendingCommandBuffers, PendingSubmitBoundary, RenderDevice, RenderGraph,
            RenderGraphSystems, RenderQueue,
        },
    },
};
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{self, BufWriter, Write},
    path::Path,
    sync::{Arc, Mutex},
};

#[derive(Resource, Default)]
pub(super) struct Frame {
    pub(super) serial: u64,
    pub(super) eye: Option<Entity>,
    pub(super) current: Option<u64>,
    pub(super) settled: bool,
    pub(super) proof_read: bool,
    pub(super) hdr_gi: Option<super::proof::Gi>,
    pub(super) issued: Option<(u64, u64, [u32; 2])>,
    owner: Option<(String, u64, u32)>,
    at_extract: Option<PendingSubmitBoundary>,
    before_submit: Option<PendingSubmitBoundary>,
}

struct Log {
    file: BufWriter<File>,
    requested: u64,
    completed: u64,
    drained: bool,
    error: Option<String>,
}
#[derive(Resource, Clone)]
pub(super) struct Witness(Arc<Mutex<Log>>);
impl Witness {
    pub(super) fn failure(&self) -> Option<String> {
        self.0.lock().unwrap().error.clone()
    }

    pub(super) fn finish(&self) -> io::Result<bool> {
        let mut log = self.0.lock().unwrap();
        if let Some(error) = &log.error {
            return Err(io::Error::other(error.clone()));
        }
        if !log.drained || log.completed != log.requested {
            return Ok(false);
        }
        log.file.flush()?;
        Ok(true)
    }
}

pub(super) fn install(app: &mut App, dir: &Path, headless: bool) -> io::Result<()> {
    let witness = Witness(Arc::new(Mutex::new(Log {
        file: BufWriter::new(File::create(dir.join("submissions.jsonl"))?),
        requested: 0,
        completed: 0,
        drained: false,
        error: None,
    })));
    let owns = !app.is_plugin_added::<RenderDiagnosticsPlugin>();
    if owns {
        app.add_plugins(RenderDiagnosticsPlugin);
    }
    let gi = GiFrame::for_app(app);
    app.insert_resource(witness.clone());
    let sub = app.sub_app_mut(RenderApp);
    crate::render::gpu_frame_timing::pass_rows::install_view_tags(sub);
    sub.insert_resource(witness)
        .insert_resource(RawGpuPassSpans::new(owns))
        .insert_resource(gi)
        .init_resource::<Frame>()
        .add_systems(ExtractSchedule, latch)
        .add_systems(
            RenderGraph,
            (
                boundary
                    .after(RenderGraphSystems::Render)
                    .before(RenderGraphSystems::Submit),
                submitted
                    .after(RenderGraphSystems::Submit)
                    .before(RenderGraphSystems::Finish),
            ),
        );
    if headless {
        sub.add_systems(
            Render,
            wait_for_cost_submission
                .after(RenderSystems::Render)
                .before(RenderSystems::Cleanup),
        );
    }
    Ok(())
}

// The cost proof collects every held-frame timestamp and joins depth to the
// live GI publication. Without a swapchain, drain this diagnostic's submission
// before extracting another frame. The wait sits outside the measured graph.
fn wait_for_cost_submission(device: Res<RenderDevice>, witness: Res<Witness>) {
    if let Err(error) = device.poll(wgpu::PollType::Wait {
        submission_index: None,
        timeout: Some(ROUTE_TIMEOUT),
    }) {
        witness
            .0
            .lock()
            .unwrap()
            .error
            .get_or_insert_with(|| format!("waiting for the GPU submission: {error}"));
    }
}

fn latch(
    mut frame: ResMut<Frame>,
    mut gi: ResMut<GiFrame>,
    rt: Extract<Res<Runtime>>,
    publication: Extract<Res<Published>>,
    eye: Extract<Query<Entity, With<crate::render::MainEye>>>,
    mut queue: ResMut<RenderQueue>,
    mut pending: ResMut<PendingCommandBuffers>,
) {
    gi.reset();
    frame.serial += 1;
    frame.issued = None;
    frame.proof_read = false;
    frame.hdr_gi = None;
    frame.eye = eye.single().ok();
    let owner = rt.owner.as_ref().filter(|o| {
        Some(o.eye) == frame.eye
            && o.draws.as_ref().is_some_and(|pages| pages.current())
            && publication.expected == Some(rt.serial)
            && !publication.rejected(rt.serial)
    });
    frame.current = owner.map(|_| rt.serial);
    frame.owner = owner.map(|o| (o.space.clone(), o.revision, o.crossing));
    frame.settled = frame.current.is_some()
        && (publication.volume_ready() || publication.dark == frame.current);
    frame.before_submit = None;
    frame.at_extract = Some(PendingSubmitBoundary::observe(&mut queue, &mut pending));
}

fn boundary(
    mut frame: ResMut<Frame>,
    queue: Res<RenderQueue>,
    pending: Res<PendingCommandBuffers>,
) {
    frame.before_submit = PendingSubmitBoundary::snapshot(&queue, &pending);
}

#[allow(clippy::too_many_arguments)]
fn submitted(
    frame: Res<Frame>,
    phase: Res<Phase>,
    gi: Res<GiFrame>,
    scenes: Option<Res<Scenes>>,
    results: Query<&DirectSunSegments>,
    mut recorder: ResMut<DiagnosticsRecorder>,
    queue: Res<RenderQueue>,
    pending: Res<PendingCommandBuffers>,
    witness: Res<Witness>,
) {
    if *phase == Phase::Drain {
        witness.0.lock().unwrap().drained = true;
        return;
    }
    let submission = PendingSubmitBoundary::submitted_batch(
        frame.at_extract,
        frame.before_submit,
        PendingSubmitBoundary::snapshot(&queue, &pending),
    );
    let queue_state = match submission {
        Ok(s) => json!({"id":s.queue_id,"submit":s.submitted}),
        Err(reason) => json!({"error":reason}),
    };
    let output_bytes: u64 = results.iter().map(|r| r.0.size()).sum();
    let scene = scenes.as_ref().and_then(|s| s.0.as_ref()).map(|s| {
        json!({
            "job":s.generation,"tlas_handles":1,"handles":crate::rtgi::timing::handles(&s.tlas,&s.surfaces,&s.normals,&s.unknown),"surface_bytes":s.surfaces.size(),
            "normal_bytes":s.normals.size(),"unknown_bytes":s.unknown.size(),
        })
    });
    let mut row = json!({
        "serial":frame.serial,"phase":format!("{phase:?}",phase=*phase),
        "eye":frame.eye.map(Entity::to_bits),"current_job":frame.current,"owner":frame.owner,
        "settled":frame.settled,"proof_read":frame.proof_read,"hdr_gi":frame.hdr_gi,"queue":queue_state,"issued":frame.issued,
        "direct_enabled":scenes.is_some(),"private_output_bytes":output_bytes,
        "retained_shared":scene,"shared_build":gi.shared_scene,"gi_update_seen":gi.update_seen,
        "gi_expected":Stage::ALL.iter().map(|s|(s.label(),gi.expected[*s as usize])).collect::<std::collections::BTreeMap<_,_>>(),
        "gi_atlas_bytes":gi.atlas_bytes,"gi_range_upload_bytes":gi.range_upload_bytes
    });
    let witness = witness.clone();
    witness.0.lock().unwrap().requested += 1;
    recorder.observe_submitted_gpu_spans(move |raw| {
        row["status"]=json!(raw.status);
        row["omitted"]=json!(raw.omitted);
        row["period_ns"]=json!(raw.period_ns);
        row["spans"]=Value::Array(raw.spans.into_iter().filter_map(|s|{
            let leaf=s.path.rsplit('/').next()?;
            if !(leaf.starts_with("rt_sun_") || leaf.starts_with("rtgi_") || s.view.is_some() && matches!(leaf,"camera_schedule"|"main_opaque_pass"|"deferred_lighting")) {return None;}
            Some(json!({"label":leaf,"begin":s.begin,"end":s.end,"status":s.status,"job":s.job_id,
                "camera":s.view.map(|v|v.camera),"role":s.view.map(|v|v.role),"producer":s.pending_owner}))
        }).collect());
        let mut log=witness.0.lock().unwrap();
        if let Err(e)=serde_json::to_writer(&mut log.file,&row).map_err(io::Error::from)
            .and_then(|_|log.file.write_all(b"\n")) {log.error=Some(e.to_string());}
        log.completed+=1;
    });
}
