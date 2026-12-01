//! Startup stage ownership shared by the CPU preparation and the first present.

use std::{
    error::Error,
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::Instant,
};

#[cfg(windows)]
mod native;

use bevy::{
    diagnostic::FrameCount,
    prelude::*,
    render::view::window::{WindowPresentDraws, WindowPresentPlugin, WindowPresentRequest},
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
    work: impl FnOnce(&AtomicBool) -> Result<T, Box<dyn Error>> + Send,
) -> Result<T, Box<dyn Error>> {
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
    if current() {
        Ok(())
    } else {
        Err(canceled())
    }
}

/// A cache writer can lose its predecessor while preparing immutable inputs.
/// Reopen the current store and revalidate it before admitting it to startup.
pub(crate) fn retry_cache_publication<T>(
    mut prepare: impl FnMut() -> Result<T, mundus_world::WorldError>,
) -> Result<T, mundus_world::WorldError> {
    for _ in 0..3 {
        let result = prepare();
        if !result.as_ref().is_err_and(|error| error.is_publication_conflict()) {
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
    present: Option<PendingPresent>,
    candidate_generation: Option<u64>,
    next_token: u64,
}

struct PendingPresent {
    camera: Entity,
    window: Entity,
    token: u64,
    request: WindowPresentRequest,
    window_title: String,
}

pub(crate) struct PresentCandidate {
    camera: Entity,
    token: u64,
    pub(crate) generation: u64,
    request: WindowPresentRequest,
    timeline: Timeline,
}

impl PresentCandidate {
    pub(crate) fn approve(&self, frame: u32, draws: &mut WindowPresentDraws) -> bool {
        draws.approve(self.camera, frame, &self.request);
        if self.timeline.stage() != Stage::InitialStreaming {
            return false;
        }
        self.timeline.enter(Stage::FirstWorldFrame);
        true
    }

    pub(crate) fn diagnostic_stamp(&self) -> Option<(u64, u128)> {
        self.timeline
            .detailed
            .then(|| (self.token, self.timeline.elapsed_us(Instant::now())))
    }
}

impl InitialLoad {
    pub(crate) fn present_candidate(&self) -> Option<PresentCandidate> {
        let pending = self.present.as_ref()?;
        Some(PresentCandidate {
            camera: pending.camera,
            token: pending.token,
            generation: self.candidate_generation?,
            request: pending.request.clone(),
            timeline: self.timeline.clone(),
        })
    }
}

pub(crate) fn install(app: &mut App, timeline: Timeline) {
    crate::startup_coverage::install_initial(app, timeline.origin);
    app.insert_resource(StreamingPhase::InitialLoading)
        .insert_resource(InitialLoad {
            timeline,
            present: None,
            candidate_generation: None,
            next_token: 1,
        })
        .add_plugins(WindowPresentPlugin)
        .add_systems(
            First,
            (
                initial_streaming.run_if(run_once),
                consume_present.run_if(initial_loading),
            )
                .chain()
                .before(begin_publication_frame),
        )
        .add_systems(
            Last,
            request_present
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

fn request_present(
    mut commands: Commands,
    mut load: ResMut<InitialLoad>,
    frame: Res<FrameCount>,
    coverage: Res<StartupCoverage>,
    main: Query<Entity, With<MainEye>>,
    mut windows: Query<(Entity, &mut Window), With<PrimaryWindow>>,
) {
    let (Ok(camera), Ok((window, mut window_state))) = (main.single(), windows.single_mut()) else {
        load.candidate_generation = None;
        return;
    };
    if load
        .present
        .as_ref()
        .is_some_and(|pending| pending.camera != camera || pending.window != window)
        && let Some(pending) = load.present.take()
    {
        pending.request.cancel();
        commands
            .entity(pending.camera)
            .remove::<WindowPresentRequest>();
    }
    if load.present.is_none() {
        let token = load.next_token;
        let request = WindowPresentRequest::new(window, token).pace_covered_frames();
        load.next_token += 1;
        commands.entity(camera).insert(request.clone());
        let title = std::mem::replace(&mut window_state.title, "Mundus · Loading world".into());
        load.present = Some(PendingPresent {
            camera,
            window,
            token,
            request,
            window_title: title,
        });
        if load.timeline.detailed {
            eprintln!(
                "mundus_startup event=loading_cover_requested elapsed_us={} app_frame={} token={token} camera={} window={} client_width={} client_height={} requested_present_mode={:?}",
                load.timeline.elapsed_us(Instant::now()),
                frame.0,
                camera.to_bits(),
                window.to_bits(),
                window_state.physical_width(),
                window_state.physical_height(),
                window_state.present_mode,
            );
        }
    }
    let generation = coverage.present_candidate_generation();
    if load.timeline.detailed
        && generation != load.candidate_generation
        && let Some(generation) = generation
        && let Some(pending) = &load.present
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

fn consume_present(
    mut commands: Commands,
    mut load: ResMut<InitialLoad>,
    frame: Res<FrameCount>,
    mut phase: ResMut<StreamingPhase>,
    mut windows: Query<&mut Window>,
) {
    let Some(pending) = &load.present else {
        return;
    };
    let Some(receipt) = pending.request.take() else {
        return;
    };
    if receipt.camera != pending.camera || receipt.window != pending.window {
        return;
    }
    if let Ok(mut window) = windows.get_mut(pending.window) {
        window.title.clone_from(&pending.window_title);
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
        .remove::<WindowPresentRequest>();
    load.present = None;
    *phase = StreamingPhase::Gameplay;
    load.timeline.enter(Stage::Gameplay);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gameplay_follows_the_loaded_frame_handoff_stage() {
        assert!(Stage::Gameplay.follows(Stage::FirstWorldFrame));
        assert!(!Stage::Gameplay.follows(Stage::InitialStreaming));
        assert!(Stage::WorldInitialization.follows(Stage::Publication));
        assert!(!Stage::WorldInitialization.follows(Stage::Generation));
    }
}
