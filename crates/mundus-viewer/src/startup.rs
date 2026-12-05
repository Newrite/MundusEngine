//! Startup stages from CPU preparation through delivery of the first world frame.

use std::{
    error::Error,
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::Instant,
};

#[cfg(windows)]
mod native;

use bevy::{
    camera::{NormalizedRenderTarget, RenderTarget},
    diagnostic::FrameCount,
    prelude::*,
    render::{
        RenderApp,
        render_asset::RenderAssets,
        texture::GpuImage,
        view::{
            image_output::{ImageOutputDraws, ImageOutputRequest},
            window::{WindowPresentDraws, WindowPresentPlugin, WindowPresentRequest},
        },
    },
    window::PrimaryWindow,
};

use crate::{
    frame_budget::{StreamingPhase, begin_publication_frame},
    render::MainEye,
    startup_coverage::StartupCoverage,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stage {
    EngineVfs,
    EffectiveContent,
    TerrainPreparation,
    FarGeometryPreparation,
    PlacementPreparation,
    CacheValidation,
    Generation,
    Publication,
    WorldInitialization,
    InitialStreaming,
    FirstWorldFrame,
    Gameplay,
}

impl Stage {
    fn name(self) -> &'static str {
        match self {
            Self::EngineVfs => "engine_vfs",
            Self::EffectiveContent => "effective_content",
            Self::TerrainPreparation => "terrain_preparation",
            Self::FarGeometryPreparation => "far_geometry_preparation",
            Self::PlacementPreparation => "placement_preparation",
            Self::CacheValidation => "cache_validation",
            Self::Generation => "generation",
            Self::Publication => "publication",
            Self::WorldInitialization => "world_initialization",
            Self::InitialStreaming => "initial_streaming",
            Self::FirstWorldFrame => "first_world_frame",
            Self::Gameplay => "gameplay",
        }
    }

    fn follows(self, previous: Self) -> bool {
        self as u8 == previous as u8 + 1
    }
}

#[derive(Clone)]
pub(crate) struct Timeline {
    origin: Instant,
    state: Arc<Mutex<(Stage, Instant)>>,
    detailed: bool,
}

impl Timeline {
    pub(crate) fn new(origin: Instant, detailed: bool) -> Self {
        #[cfg(windows)]
        native::clock_anchor(origin);
        eprintln!("mundus_startup event=stage_started stage=engine_vfs elapsed_us=0");
        Self {
            origin,
            state: Arc::new(Mutex::new((Stage::EngineVfs, origin))),
            detailed,
        }
    }

    pub(crate) fn enter(&self, next: Stage) {
        let mut stage = self.state.lock().expect("startup timeline");
        assert!(next.follows(stage.0), "{next:?} after {:?}", stage.0);
        let now = Instant::now();
        let elapsed = self.elapsed_us(now);
        eprintln!(
            "mundus_startup event=stage_finished stage={} elapsed_us={} duration_us={}",
            stage.0.name(),
            elapsed,
            now.duration_since(stage.1).as_micros(),
        );
        *stage = (next, now);
        eprintln!(
            "mundus_startup event=stage_started stage={} elapsed_us={elapsed}",
            next.name(),
        );
    }

    pub(crate) fn stage(&self) -> Stage {
        self.state.lock().expect("startup timeline").0
    }

    pub(crate) fn elapsed_us(&self, at: Instant) -> u128 {
        at.saturating_duration_since(self.origin).as_micros()
    }
}

/// CPU preparation returns data only. The loading window remains owned and
/// pumped by the platform event thread, with no world or GPU scene installed.
pub(crate) fn prepare<T: Send>(
    timeline: &Timeline,
    headless: bool,
    work: impl FnOnce(&AtomicBool) -> Result<T, Box<dyn Error>> + Send,
) -> Result<T, Box<dyn Error>> {
    if headless {
        return work(&AtomicBool::new(true));
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = timeline;
        work(&AtomicBool::new(true))
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        #[cfg(windows)]
        use std::sync::atomic::Ordering;
        use std::{
            sync::mpsc::{RecvTimeoutError, sync_channel},
            time::Duration,
        };
        let alive = AtomicBool::new(true);
        std::thread::scope(|scope| {
            let (sender, receiver) = sync_channel(1);
            #[cfg(windows)]
            let mut shell = native::LoadingShell::open(timeline);
            #[cfg(not(windows))]
            let _ = timeline;

            let alive = &alive;
            scope.spawn(move || {
                let _ = sender.send(work(alive).map_err(|error| error.to_string()));
            });
            loop {
                let result = receiver.recv_timeout(Duration::from_millis(16));
                #[cfg(windows)]
                if let Some(shell) = &mut shell
                    && !shell.update(timeline.stage())
                {
                    alive.store(false, Ordering::Release);
                    return Err(canceled().into());
                }
                match result {
                    Ok(result) => return result.map_err(Into::into),
                    Err(RecvTimeoutError::Disconnected) => {
                        return Err("startup worker stopped without a prepared world".into());
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                }
            }
        })
    }
}

fn canceled() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::Interrupted, "startup canceled")
}

pub(crate) fn require_current(current: impl Fn() -> bool) -> std::io::Result<()> {
    if current() { Ok(()) } else { Err(canceled()) }
}

/// A cache writer can lose its predecessor while preparing immutable inputs.
/// Reopen the current store and revalidate it before admitting it to startup.
pub(crate) fn retry_cache_publication<T>(
    mut prepare: impl FnMut() -> Result<T, mundus_world::WorldError>,
) -> Result<T, mundus_world::WorldError> {
    for _ in 0..3 {
        let result = prepare();
        if !result
            .as_ref()
            .is_err_and(|error| error.is_publication_conflict())
        {
            return result;
        }
    }
    prepare()
}

pub(crate) fn host_budget(settings: crate::memory::Settings) -> u64 {
    let mut host = sysinfo::System::new();
    host.refresh_memory();
    let available = if host.total_memory() == 0 {
        settings.fallback_host_bytes.get()
    } else {
        let physical = host.available_memory();
        host.cgroup_limits()
            .map_or(physical, |group| physical.min(group.free_memory))
            .saturating_sub(settings.host_headroom_bytes)
    };
    settings
        .host_limit_bytes
        .map_or(available, |limit| available.min(limit.get()))
}

#[derive(Resource)]
pub(crate) struct InitialLoad {
    timeline: Timeline,
    output: Option<PendingOutput>,
    candidate_generation: Option<u64>,
    next_token: u64,
}

struct PendingOutput {
    camera: Entity,
    token: u64,
    request: OutputRequest,
}

#[derive(Clone)]
enum OutputRequest {
    Window {
        entity: Entity,
        request: WindowPresentRequest,
        title: Arc<str>,
    },
    Image {
        image: AssetId<Image>,
        request: ImageOutputRequest,
    },
}

impl OutputRequest {
    fn matches(&self, target: &NormalizedRenderTarget) -> bool {
        match (self, target) {
            (Self::Window { entity, .. }, NormalizedRenderTarget::Window(window)) => {
                *entity == window.entity()
            }
            (Self::Image { image, .. }, NormalizedRenderTarget::Image(target)) => {
                *image == target.handle.id()
            }
            _ => false,
        }
    }
}

pub(crate) struct FrameCandidate {
    pub(crate) camera: Entity,
    token: u64,
    pub(crate) generation: u64,
    request: OutputRequest,
    timeline: Timeline,
}

impl FrameCandidate {
    pub(crate) fn approve(&self, frame: u32, world: &mut World) -> Option<bool> {
        match &self.request {
            OutputRequest::Window { request, .. } => {
                world.get_resource_mut::<WindowPresentDraws>()?.approve(
                    self.camera,
                    frame,
                    request,
                );
            }
            OutputRequest::Image { image, request } => {
                let view = world
                    .resource::<RenderAssets<GpuImage>>()
                    .get(*image)?
                    .texture_view
                    .id();
                if !world.get_resource_mut::<ImageOutputDraws>()?.approve(
                    request,
                    frame,
                    self.generation,
                    view,
                ) {
                    return None;
                }
            }
        }
        let first = self.timeline.stage() == Stage::InitialStreaming;
        if first {
            self.timeline.enter(Stage::FirstWorldFrame);
        }
        Some(first)
    }

    pub(crate) fn diagnostic_stamp(&self) -> Option<(u64, u128)> {
        self.timeline
            .detailed
            .then(|| (self.token, self.timeline.elapsed_us(Instant::now())))
    }
}

impl InitialLoad {
    pub(crate) fn frame_candidate(&self) -> Option<FrameCandidate> {
        let pending = self.output.as_ref()?;
        Some(FrameCandidate {
            camera: pending.camera,
            token: pending.token,
            generation: self.candidate_generation?,
            request: pending.request.clone(),
            timeline: self.timeline.clone(),
        })
    }
}

pub(crate) fn install(app: &mut App, timeline: Timeline, headless: bool) {
    crate::startup_coverage::install_initial(app, timeline.origin);
    if headless {
        app.sub_app_mut(RenderApp)
            .init_resource::<ImageOutputDraws>();
    } else {
        app.add_plugins(WindowPresentPlugin);
    }
    app.insert_resource(StreamingPhase::InitialLoading)
        .insert_resource(InitialLoad {
            timeline,
            output: None,
            candidate_generation: None,
            next_token: 1,
        })
        .add_systems(
            First,
            (
                initial_streaming.run_if(run_once),
                consume_frame.run_if(initial_loading),
            )
                .chain()
                .before(begin_publication_frame),
        )
        .add_systems(
            Last,
            request_frame
                .after(crate::startup_coverage::sample)
                .run_if(initial_loading),
        );
}

fn initial_loading(phase: Res<StreamingPhase>) -> bool {
    phase.is_initial_loading()
}

pub(crate) fn gameplay(phase: Option<Res<StreamingPhase>>) -> bool {
    phase.is_none_or(|phase| !phase.is_initial_loading())
}

fn initial_streaming(load: Res<InitialLoad>) {
    load.timeline.enter(Stage::InitialStreaming);
}

fn request_frame(
    mut commands: Commands,
    mut load: ResMut<InitialLoad>,
    frame: Res<FrameCount>,
    coverage: Res<StartupCoverage>,
    main: Query<(Entity, &RenderTarget), With<MainEye>>,
    mut windows: Query<(Entity, &mut Window), With<PrimaryWindow>>,
) {
    let primary = windows.single_mut().ok();
    let target = main.single().ok().and_then(|(camera, target)| {
        let window = primary.as_ref().map(|(entity, _)| *entity);
        Some((camera, target.normalize(window)?))
    });
    let mut primary = primary;
    if load.output.as_ref().is_some_and(|pending| {
        !target.as_ref().is_some_and(|(camera, target)| {
            pending.camera == *camera && pending.request.matches(target)
        })
    }) {
        let pending = load.output.take().expect("checked pending output");
        if let OutputRequest::Window {
            entity,
            request,
            title,
        } = pending.request
        {
            request.cancel();
            commands
                .entity(pending.camera)
                .try_remove::<WindowPresentRequest>();
            if let Some((window, state)) = &mut primary
                && entity == *window
            {
                state.title = title.to_string();
            }
        }
    }
    let Some((camera, target)) = target else {
        load.candidate_generation = None;
        return;
    };
    if load.output.is_none() {
        let token = load.next_token;
        let request = match (target, primary) {
            (NormalizedRenderTarget::Window(target), Some((entity, mut window)))
                if target.entity() == entity =>
            {
                let request = WindowPresentRequest::new(entity, token).pace_covered_frames();
                commands.entity(camera).insert(request.clone());
                let title =
                    std::mem::replace(&mut window.title, "Mundus · Loading world".into()).into();
                if load.timeline.detailed {
                    eprintln!(
                        "mundus_startup event=loading_cover_requested elapsed_us={} app_frame={} token={token} camera={} window={} client_width={} client_height={} requested_present_mode={:?}",
                        load.timeline.elapsed_us(Instant::now()),
                        frame.0,
                        camera.to_bits(),
                        entity.to_bits(),
                        window.physical_width(),
                        window.physical_height(),
                        window.present_mode,
                    );
                }
                OutputRequest::Window {
                    entity,
                    request,
                    title,
                }
            }
            (NormalizedRenderTarget::Image(target), _) => {
                let image = target.handle.id();
                OutputRequest::Image {
                    image,
                    request: ImageOutputRequest::new(camera, image),
                }
            }
            _ => return,
        };
        load.next_token += 1;
        load.output = Some(PendingOutput {
            camera,
            token,
            request,
        });
    }
    let generation = coverage.frame_candidate_generation();
    if load.timeline.detailed
        && generation != load.candidate_generation
        && let Some(generation) = generation
        && let Some(pending) = &load.output
    {
        eprintln!(
            "mundus_startup event=initial_world_ready elapsed_us={} app_frame={} token={} generation={generation}",
            load.timeline.elapsed_us(Instant::now()),
            frame.0,
            pending.token,
        );
    }
    load.candidate_generation = generation;
}

fn consume_frame(
    mut commands: Commands,
    mut load: ResMut<InitialLoad>,
    frame: Res<FrameCount>,
    mut phase: ResMut<StreamingPhase>,
    main: Query<(Entity, &RenderTarget), With<MainEye>>,
    mut windows: Query<&mut Window>,
) {
    let Some(pending) = &load.output else {
        return;
    };
    match &pending.request {
        OutputRequest::Window {
            entity,
            request,
            title,
        } => {
            let Some(receipt) = request.take() else {
                return;
            };
            if receipt.camera != pending.camera || receipt.window != *entity {
                return;
            }
            if let Ok(mut window) = windows.get_mut(*entity) {
                window.title = title.to_string();
            }
            let before_us = load.timeline.elapsed_us(receipt.before);
            let after_us = load.timeline.elapsed_us(receipt.after);
            if load.timeline.detailed {
                eprintln!(
                    "mundus_startup event=loaded_frame_handoff render_frame={} token={} before_us={before_us} after_us={after_us} consumed_app_frame={} camera={} window={}",
                    receipt.render_frame,
                    receipt.token,
                    frame.0,
                    receipt.camera.to_bits(),
                    receipt.window.to_bits(),
                );
            } else {
                eprintln!(
                    "mundus_startup event=loaded_frame_handoff render_frame={} token={} before_us={before_us} after_us={after_us}",
                    receipt.render_frame, receipt.token,
                );
            }
            commands
                .entity(pending.camera)
                .try_remove::<WindowPresentRequest>();
        }
        OutputRequest::Image { image, request } => {
            let Some(receipt) = request.take() else {
                return;
            };
            let current = main.single().is_ok_and(|(camera, target)| {
                camera == receipt.camera
                    && matches!(target, RenderTarget::Image(target) if target.handle.id() == *image)
            });
            if !current
                || receipt.image != *image
                || load.candidate_generation != Some(receipt.generation)
            {
                load.output = None;
                return;
            }
            let encoded_us = load.timeline.elapsed_us(receipt.encoded);
            let completed_us = load.timeline.elapsed_us(receipt.completed);
            eprintln!(
                "mundus_startup event=loaded_offscreen_frame render_frame={} token={} generation={} encoded_us={encoded_us} completed_us={completed_us} consumed_app_frame={} camera={} image={image:?}",
                receipt.render_frame,
                pending.token,
                receipt.generation,
                frame.0,
                receipt.camera.to_bits(),
            );
        }
    }
    load.output = None;
    *phase = StreamingPhase::Gameplay;
    load.timeline.enter(Stage::Gameplay);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_gameplay_waits_for_current_camera_image_and_generation() {
        use bevy::{ecs::system::RunSystemOnce, render::render_resource::TextureViewId};

        let mut world = World::new();
        let mut images = Assets::<Image>::default();
        let image = images.add(Image::default());
        let next_image = images.add(Image::default());
        let camera = world
            .spawn((MainEye, RenderTarget::Image(image.clone().into())))
            .id();
        let now = Instant::now();
        let timeline = Timeline {
            origin: now,
            state: Arc::new(Mutex::new((Stage::FirstWorldFrame, now))),
            detailed: false,
        };
        world.insert_resource(FrameCount(5));
        world.insert_resource(StreamingPhase::InitialLoading);
        let candidate_generation = Some(3);
        for (generation, current_image, ready) in [
            (2, &image, false),
            (3, &next_image, false),
            (3, &image, true),
        ] {
            world
                .entity_mut(camera)
                .insert(RenderTarget::Image(current_image.clone().into()));
            let request = ImageOutputRequest::new(camera, image.id());
            let mut draws = ImageOutputDraws::default();
            let view = TextureViewId::new();
            assert!(draws.approve(&request, 4, generation, view));
            let complete = draws.record(camera, image.id(), 4, view).unwrap();
            world.insert_resource(InitialLoad {
                timeline: timeline.clone(),
                output: Some(PendingOutput {
                    camera,
                    token: 1,
                    request: OutputRequest::Image {
                        image: image.id(),
                        request,
                    },
                }),
                candidate_generation,
                next_token: 2,
            });
            world.run_system_once(consume_frame).unwrap();
            assert!(world.resource::<StreamingPhase>().is_initial_loading());
            complete();
            world.run_system_once(consume_frame).unwrap();
            assert_eq!(
                world.resource::<StreamingPhase>().is_initial_loading(),
                !ready
            );
            assert!(world.resource::<InitialLoad>().output.is_none());
        }
        assert_eq!(timeline.stage(), Stage::Gameplay);
    }

    #[test]
    fn gameplay_follows_the_loaded_frame_handoff_stage() {
        assert!(Stage::Gameplay.follows(Stage::FirstWorldFrame));
        assert!(!Stage::Gameplay.follows(Stage::InitialStreaming));
        assert!(Stage::WorldInitialization.follows(Stage::Publication));
        assert!(!Stage::WorldInitialization.follows(Stage::Generation));
    }
}
