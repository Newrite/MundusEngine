use super::{SIZE, Scene, eye_pose, marker_mean, marker_pixel};
use bevy::{
    asset::AssetId,
    camera::NormalizedRenderTarget,
    diagnostic::FrameCount,
    pbr::{PlanarBinding, PlanarWaterCapture, PlanarWaterLink, PlanarWaterReceiver},
    prelude::*,
    render::{
        RenderApp,
        camera::ExtractedCamera,
        diagnostic::{DiagnosticsRecorder, RenderDiagnosticsPlugin},
        renderer::{
            PendingCommandBuffers, PendingSubmitBoundary, RenderGraph, RenderGraphSystems,
            RenderQueue,
        },
        view::{
            ExtractedView,
            screenshot::{Capturing, Screenshot, ScreenshotCaptured},
        },
    },
};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const OPTICAL_DEADLINE: Duration = Duration::from_millis(100);
const RECEIPT_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Default, Resource)]
struct Observations(Arc<Mutex<BTreeMap<u32, Frame>>>);

#[derive(Clone, Copy)]
struct Request {
    link: PlanarWaterLink,
    control: Entity,
    targets: [AssetId<Image>; 2],
}

struct Frame {
    request: Request,
    captured: [Option<u32>; 2],
    images: [Option<image::RgbImage>; 2],
    render: Option<Result<RenderReceipt, String>>,
    completed: Option<Instant>,
}

struct RenderReceipt {
    producer: PlanarWaterLink,
    receiver: PlanarWaterLink,
    bound: bool,
    queue: u64,
    submission: u64,
}

#[derive(Default, Resource)]
struct Boundaries {
    start: Option<PendingSubmitBoundary>,
    before: Option<PendingSubmitBoundary>,
}

enum Step {
    Idle,
    Old {
        frame: u32,
        started: Instant,
    },
    Fallback {
        frame: u32,
        cut: Instant,
        queue: u64,
        previous_submit: u64,
    },
    Waiting {
        fallback: u32,
        current: u32,
        cut: Instant,
        queue: u64,
        previous_submit: u64,
    },
    Finished,
}

pub(super) struct Transition {
    observations: Observations,
    step: Step,
}

pub(super) fn install(app: &mut App) -> Transition {
    let observations = Observations::default();
    app.add_plugins(RenderDiagnosticsPlugin);
    app.sub_app_mut(RenderApp)
        .insert_resource(observations.clone())
        .init_resource::<Boundaries>()
        .add_systems(
            RenderGraph,
            (
                start.before(RenderGraphSystems::Begin),
                before_submit
                    .after(RenderGraphSystems::Render)
                    .before(RenderGraphSystems::Submit),
                after_submit
                    .after(RenderGraphSystems::Submit)
                    .before(RenderGraphSystems::Finish),
            ),
        );
    Transition {
        observations,
        step: Step::Idle,
    }
}

impl Transition {
    pub(super) fn active(&self) -> bool {
        !matches!(self.step, Step::Idle | Step::Finished)
    }

    pub(super) fn step(
        &mut self,
        app_frame: u32,
        scene: &Scene,
        [lit, shadowed, environment]: [[f32; 3]; 3],
        dir: &Path,
        commands: &mut Commands,
    ) -> Result<bool, String> {
        // Stage 29 has independently verified the fully lit donor and the control eye.
        let old = PlanarWaterLink {
            revision: 2,
            ..scene.link
        };
        let fresh = PlanarWaterLink { revision: 4, ..old };
        self.step = match self.step {
            Step::Idle => {
                if lit[0] <= shadowed[0] + 12.
                    || lit[0] <= environment[0] + 12.
                    || environment[2] <= shadowed[2] + 12.
                {
                    return Err(
                        "lit, blocked and environment controls are not optically distinct".into(),
                    );
                }
                Step::Old {
                    frame: self.request(app_frame, scene, commands),
                    started: Instant::now(),
                }
            }
            Step::Old { frame, started } => {
                let Some(image) = self.take_frame(frame, started)? else {
                    return Ok(false);
                };
                check(&image, old, old, true, [lit, environment])?;
                save("old", frame, &image, dir)?;
                let old_render = receipt(&image)?;
                let cut = Instant::now();
                // Keep the previous producer running during this cut. Its real output
                // must not satisfy the new consumer even though the target is unchanged.
                commands.entity(old.eye).insert(PlanarWaterReceiver(fresh));
                commands.entity(scene.blocker).insert(Visibility::Visible);
                Step::Fallback {
                    frame: self.request(app_frame, scene, commands),
                    cut,
                    queue: old_render.queue,
                    previous_submit: old_render.submission,
                }
            }
            Step::Fallback {
                frame,
                cut,
                queue,
                previous_submit,
            } => {
                commands
                    .entity(old.mirror)
                    .insert(PlanarWaterCapture(fresh));
                let current = self.request(app_frame, scene, commands);
                if frame.checked_add(1) != Some(current) {
                    return Err(
                        "the first fresh frame is not the fallback frame's successor".into(),
                    );
                }
                Step::Waiting {
                    fallback: frame,
                    current,
                    cut,
                    queue,
                    previous_submit,
                }
            }
            Step::Waiting {
                fallback,
                current,
                cut,
                queue,
                previous_submit,
            } => {
                let mut frames = self.observations.0.lock().unwrap();
                if ![fallback, current]
                    .into_iter()
                    .all(|frame| frames[&frame].ready())
                {
                    if cut.elapsed() > RECEIPT_TIMEOUT {
                        return Err("missing completed transition frame or readback".into());
                    }
                    return Ok(false);
                }
                let first = frames.remove(&fallback).unwrap();
                let second = frames.remove(&current).unwrap();
                drop(frames);
                check(&first, old, fresh, false, [environment, environment])?;
                check(&second, fresh, fresh, true, [shadowed, environment])?;
                let gap = receipt(&first)?;
                let recovered = receipt(&second)?;
                if gap.queue != queue
                    || recovered.queue != queue
                    || !(previous_submit < gap.submission && gap.submission < recovered.submission)
                {
                    return Err(
                        "transition submissions are unordered or on different queues".into(),
                    );
                }
                let fallback_completed = first.completed.unwrap();
                let recovered_completed = second.completed.unwrap();
                if cut >= fallback_completed || fallback_completed > recovered_completed {
                    return Err("GPU completion is out of transition order".into());
                }
                let fallback_elapsed = fallback_completed.duration_since(cut);
                let recovered_elapsed = recovered_completed.duration_since(cut);
                save("fallback", fallback, &first, dir)?;
                save("current", current, &second, dir)?;
                println!(
                    "planar transition fallback_frame={fallback} current_frame={current} fallback_complete_ms={:.3} current_complete_ms={:.3}",
                    fallback_elapsed.as_secs_f64() * 1000.,
                    recovered_elapsed.as_secs_f64() * 1000.
                );
                if recovered_elapsed > OPTICAL_DEADLINE {
                    return Err(format!(
                        "optical frame completed after {recovered_elapsed:?}, exceeding {OPTICAL_DEADLINE:?}"
                    ));
                }
                // Restore stage 29 before the other opt-in controls advance.
                commands.entity(old.eye).insert(PlanarWaterReceiver(old));
                commands.entity(old.mirror).insert(PlanarWaterCapture(old));
                commands.entity(scene.blocker).insert(Visibility::Hidden);
                Step::Finished
            }
            Step::Finished => return Ok(true),
        };
        Ok(matches!(self.step, Step::Finished))
    }

    fn request(&self, app_frame: u32, scene: &Scene, commands: &mut Commands) -> u32 {
        // FrameCount advances during Last, before screenshot extraction and rendering.
        let expected = app_frame
            .checked_add(1)
            .expect("fixture frame count exhausted");
        let request = Request {
            link: scene.link,
            control: scene.cameras[1],
            targets: scene.targets.each_ref().map(|target| target.id()),
        };
        assert!(
            self.observations
                .0
                .lock()
                .unwrap()
                .insert(
                    expected,
                    Frame {
                        request,
                        captured: [None; 2],
                        images: [None, None],
                        render: None,
                        completed: None,
                    }
                )
                .is_none()
        );
        for (eye, target) in scene.targets.iter().enumerate() {
            let stamp = self.observations.clone();
            let readback = self.observations.clone();
            commands
                .spawn(Screenshot::image(target.clone()))
                .observe(move |_: On<Add<Capturing>>, frame: Res<FrameCount>| {
                    stamp.0.lock().unwrap().get_mut(&expected).unwrap().captured[eye] =
                        Some(frame.0);
                })
                .observe(move |mut event: On<ScreenshotCaptured>| {
                    let img = std::mem::take(&mut event.image)
                        .try_into_dynamic()
                        .expect("sRGB screenshot")
                        .to_rgb8();
                    readback
                        .0
                        .lock()
                        .unwrap()
                        .get_mut(&expected)
                        .unwrap()
                        .images[eye] = Some(img);
                });
        }
        expected
    }

    fn take_frame(&self, frame: u32, start: Instant) -> Result<Option<Frame>, String> {
        let mut frames = self.observations.0.lock().unwrap();
        if frames[&frame].ready() {
            Ok(frames.remove(&frame))
        } else if start.elapsed() > RECEIPT_TIMEOUT {
            Err(format!("missing completed frame {frame} or readback"))
        } else {
            Ok(None)
        }
    }
}

impl Frame {
    fn ready(&self) -> bool {
        self.render.is_some() && self.completed.is_some() && self.images.iter().all(Option::is_some)
    }
}

fn receipt(frame: &Frame) -> Result<&RenderReceipt, String> {
    frame
        .render
        .as_ref()
        .expect("completed frame")
        .as_ref()
        .map_err(Clone::clone)
}

fn check(
    frame: &Frame,
    producer: PlanarWaterLink,
    receiver: PlanarWaterLink,
    bound: bool,
    expected: [[f32; 3]; 2],
) -> Result<(), String> {
    let observed = receipt(frame)?;
    if observed.producer != producer || observed.receiver != receiver || observed.bound != bound {
        return Err(format!(
            "wrong producer/consumer: producer={:?} receiver={:?} bound={}",
            observed.producer, observed.receiver, observed.bound
        ));
    }
    for (eye, expected) in expected.into_iter().enumerate() {
        let img = frame.images[eye].as_ref().expect("completed image pair");
        if img.dimensions() != SIZE {
            return Err(format!("wrong output extent {:?}", img.dimensions()));
        }
        let actual = marker_mean(img, marker_pixel(eye_pose()));
        if !actual
            .into_iter()
            .zip(expected)
            .all(|(a, e)| (a - e).abs() < 3.)
        {
            return Err(format!(
                "eye {eye} water ROI {actual:?}, expected {expected:?}"
            ));
        }
    }
    Ok(())
}

fn save(phase: &str, app_frame: u32, frame: &Frame, dir: &Path) -> Result<(), String> {
    if frame.captured != [Some(app_frame); 2] {
        return Err(format!(
            "image stamp {:?} does not match submitted app frame {app_frame}",
            frame.captured
        ));
    }
    let draw = receipt(frame)?;
    for (eye, img) in frame.images.iter().enumerate() {
        let img = img.as_ref().expect("completed image pair");
        img.save(dir.join(format!("transition-{phase}-{eye}.png")))
            .map_err(|error| error.to_string())?;
        println!(
            "planar transition phase={phase} eye={eye} app_frame={app_frame} queue={} submit={} producer={} receiver={} bound={} roi={:?}",
            draw.queue,
            draw.submission,
            draw.producer.revision,
            draw.receiver.revision,
            draw.bound,
            marker_mean(img, marker_pixel(eye_pose()))
        );
    }
    Ok(())
}

fn start(
    obs: Res<Observations>,
    frame: Res<FrameCount>,
    mut boundaries: ResMut<Boundaries>,
    mut queue: ResMut<RenderQueue>,
    mut pending: ResMut<PendingCommandBuffers>,
) {
    boundaries.start = obs
        .0
        .lock()
        .unwrap()
        .contains_key(&frame.0)
        .then(|| PendingSubmitBoundary::observe(&mut queue, &mut pending));
    boundaries.before = None;
}

fn before_submit(
    mut boundaries: ResMut<Boundaries>,
    queue: Res<RenderQueue>,
    pending: Res<PendingCommandBuffers>,
) {
    if boundaries.start.is_some() {
        boundaries.before = PendingSubmitBoundary::snapshot(&queue, &pending);
    }
}

fn after_submit(
    obs: Res<Observations>,
    frame: Res<FrameCount>,
    boundaries: Res<Boundaries>,
    queue: Res<RenderQueue>,
    pending: Res<PendingCommandBuffers>,
    mut diagnostics: ResMut<DiagnosticsRecorder>,
    cameras: Query<(
        &ExtractedView,
        &ExtractedCamera,
        Option<&PlanarWaterCapture>,
        Option<&PlanarWaterReceiver>,
        Has<PlanarBinding>,
    )>,
) {
    let app_frame = frame.0;
    let Some(request) = obs
        .0
        .lock()
        .unwrap()
        .get(&app_frame)
        .map(|frame| frame.request)
    else {
        return;
    };
    let submit = PendingSubmitBoundary::submitted_batch(
        boundaries.start,
        boundaries.before,
        PendingSubmitBoundary::snapshot(&queue, &pending),
    );
    let identity = (|| {
        let submitted = submit?;
        let find = |identity| {
            cameras
                .iter()
                .find(|(view, _, _, _, _)| {
                    *view.retained_view_entity.main_entity == identity
                        && view.retained_view_entity.auxiliary_entity.is_none()
                })
                .ok_or("camera missing from extracted views")
        };
        let (_, mirror, producer, _, _) = find(request.link.mirror)?;
        let (_, eye, _, receiver, bound) = find(request.link.eye)?;
        let (_, control, _, _, control_bound) = find(request.control)?;
        let is_image = |camera: &ExtractedCamera, target| {
            matches!(&camera.target,
            Some(NormalizedRenderTarget::Image(image)) if image.handle.id() == target)
        };
        if !is_image(mirror, request.link.mirror_target)
            || !is_image(eye, request.targets[0])
            || !is_image(control, request.targets[1])
            || control_bound
            || mirror.order >= eye.order
        {
            return Err("unexpected extracted camera or target");
        }
        Ok(RenderReceipt {
            producer: producer.ok_or("mirror owner missing")?.0,
            receiver: receiver.ok_or("receiver owner missing")?.0,
            bound,
            queue: submitted.queue_id,
            submission: submitted.submitted,
        })
    })();
    let obs = obs.into_inner();
    let completion = obs.clone();
    queue.on_submitted_work_done(move || {
        completion
            .0
            .lock()
            .unwrap()
            .get_mut(&app_frame)
            .unwrap()
            .completed = Some(Instant::now());
    });
    let output = obs.clone();
    diagnostics.observe_submitted_gpu_spans(move |spans| {
        let result = identity.map_err(str::to_string).and_then(|identity| {
            let issued_exports = spans
                .spans
                .iter()
                .filter(|span| {
                    span.path.rsplit('/').next() == Some("planar_water_export")
                        && span.status == "ok"
                })
                .count();
            if spans.status != "mapped" || spans.omitted != 0 || issued_exports != 1 {
                return Err(format!(
                    "invalid mirror export receipt: status={} omitted={} draws={issued_exports}",
                    spans.status, spans.omitted
                ));
            }
            Ok(identity)
        });
        output.0.lock().unwrap().get_mut(&app_frame).unwrap().render = Some(result);
    });
}
