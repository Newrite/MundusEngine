mod authoring_residency;
mod batch;
mod geometry;
mod large_terrain_edit;
mod package_terrain;
mod terrain;
mod terrain_edit;
mod terrain_flight;

pub(crate) use authoring_residency::{
    AuthoringResidencyRoute, record as record_authoring_residency,
};
pub(crate) use batch::install_render_proof;
use geometry::{Geometry, MeshProof, MeshView};
pub(crate) use large_terrain_edit::{
    LargeTerrainEditInput, LargeTerrainEditMode, LargeTerrainEditRoute,
    drive as drive_large_terrain_edit, record as record_large_terrain_edit,
};
pub(crate) use package_terrain::{PackageTerrainRoute, record as record_package_terrain};
use terrain::{Terrain, TerrainProof, TerrainView};
pub(crate) use terrain_edit::{TerrainEditRoute, record as record_terrain_edit};
#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) use terrain_flight::FlightSegment;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use terrain_flight::{FlightEnd, FlightObservation, FlightProgress};
pub(crate) use terrain_flight::{
    FlightPitch, FlightProfile, FlightWestHold, RECEIVER_FIXTURE_ENV, TerrainFlightRoute,
    drive as drive_terrain_flight, drive_sun as drive_flight_sun, observe_startup_turn,
    record as record_terrain_flight, sample_guard as sample_flight_guard,
};

use crate::{
    Pilot, SceneIndex,
    environment::{AuthoredShadows, EnvironmentControls},
    portal::{HOLD_DISTANCE, Motion, PREFETCH_DISTANCE},
    render::Surface,
    stream::Stream,
    transform,
};
use bevy::{
    app::AppExit,
    camera::visibility::RenderLayers,
    diagnostic::{DiagnosticPath, DiagnosticsStore},
    prelude::*,
    render::view::screenshot::ScreenshotCaptured,
};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, BufWriter, Write},
    path::PathBuf,
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Spawn,
    TerrainStartup,
    Request,
    Cancel,
    LateApproach,
    LateCross,
    Warm,
    FrameCross,
    FrameHold,
    Left,
    Right,
    Oblique,
    Near,
    NearOblique,
    Cross,
    Inside,
    Far,
    ReturnApproach,
    ReturnCross,
    CompareOpen,
    Closed,
    TextureNear,
    TextureFar,
    TextureApproach,
    TextureHide,
    TextureRequest,
    TextureCancel,
    TextureRetry,
    TextureRestore,
    ClosedCross,
    ClosedHold,
    WaterPhaseZero,
    WaterPhaseShifted,
    GardenShadows,
    GardenShadowsOff,
    RestoreShadows,
    MeshNear,
    MeshCulled,
    MeshFar,
    TerrainMixed,
    TerrainFine,
    TerrainDowngrade,
    Finish,
}

struct EnvironmentCheckpoint {
    eye: Vec3,
    target: Vec3,
    scripted_seconds: f32,
    shadow_override: Option<bool>,
    screenshot: &'static str,
    next: Step,
}

impl Step {
    fn environment_checkpoint(self) -> Option<EnvironmentCheckpoint> {
        let water = (Vec3::new(-3.5, 3.5, 8.5), Vec3::new(-6.6, 0.5, 5.05));
        let garden = (Vec3::new(4.8, 3.4, 10.8), Vec3::new(5.55, 0.5, 4.8));
        let ((eye, target), scripted_seconds, shadow_override, screenshot, next) = match self {
            Self::WaterPhaseZero => (
                water,
                0.0,
                None,
                "14-water-phase-zero",
                Self::WaterPhaseShifted,
            ),
            Self::WaterPhaseShifted => (
                water,
                1.75,
                None,
                "15-water-phase-shifted",
                Self::GardenShadows,
            ),
            Self::GardenShadows => (
                garden,
                0.0,
                None,
                "16-garden-shadows",
                Self::GardenShadowsOff,
            ),
            Self::GardenShadowsOff => (
                garden,
                0.0,
                Some(false),
                "17-garden-shadows-off",
                Self::RestoreShadows,
            ),
            _ => return None,
        };
        Some(EnvironmentCheckpoint {
            eye,
            target,
            scripted_seconds,
            shadow_override,
            screenshot,
            next,
        })
    }
}

#[derive(Resource)]
pub struct Route {
    step: Step,
    frames: u32,
    started: Instant,
    last_frame: Instant,
    previous_sample: HashMap<DiagnosticPath, bevy::platform::time::Instant>,
    directory: PathBuf,
    trace: BufWriter<File>,
    diagnostics: BufWriter<File>,
    pending: usize,
    checkpoint_readback: Option<Duration>,
    before_hold: u32,
    failure: Option<String>,
    geometry: Option<MeshProof>,
    terrain: Option<TerrainProof>,
}

impl Route {
    pub fn new(directory: PathBuf) -> io::Result<Self> {
        fs::create_dir_all(&directory)?;
        let mut trace = BufWriter::new(File::create(directory.join("frames.csv"))?);
        writeln!(
            trace,
            "elapsed_ms,frame_interval_ms,step,space,x,y,z,qx,qy,qz,qw,portal_open,portal_view,resident,loading,requests,discarded,crossings,blocked"
        )?;
        let mut diagnostics = BufWriter::new(File::create(directory.join("render.csv"))?);
        writeln!(diagnostics, "arrival_ms,step,path,ms")?;
        let now = Instant::now();
        Ok(Self {
            step: Step::Spawn,
            frames: 0,
            started: now,
            last_frame: now,
            previous_sample: HashMap::new(),
            directory,
            trace,
            diagnostics,
            pending: 0,
            checkpoint_readback: None,
            before_hold: 0,
            failure: None,
            geometry: None,
            terrain: None,
        })
    }
    fn next(&mut self, step: Step) {
        self.step = step;
        self.frames = 0;
        self.checkpoint_readback = None;
    }
    fn geometry_progress(
        &mut self,
        check: impl FnOnce(&mut MeshProof) -> Result<bool, String>,
    ) -> bool {
        match self.geometry.as_mut().map(check) {
            None => true,
            Some(Ok(ready)) => ready,
            Some(Err(error)) => {
                self.failure = Some(error);
                false
            }
        }
    }
    fn next_environment(
        &mut self,
        next: Step,
        motion: &mut Motion,
        controls: &mut EnvironmentControls,
    ) {
        if let Some(checkpoint) = next.environment_checkpoint() {
            motion.0 = Some(
                Transform::from_translation(checkpoint.eye).looking_at(checkpoint.target, Vec3::Y),
            );
            controls.scripted_seconds = Some(checkpoint.scripted_seconds);
            controls.shadow_override = checkpoint.shadow_override;
        } else {
            controls.scripted_seconds = Some(0.0);
            controls.shadow_override = None;
        }
        self.next(next);
    }
    fn capture_checkpoint(&mut self, commands: &mut Commands, name: &str) -> bool {
        if self.checkpoint_readback.is_none() && self.pending == 0 {
            self.request_screenshot(commands, name, true);
        }
        self.checkpoint_readback.is_some()
    }
    fn terrain_checkpoint(
        &mut self,
        commands: &mut Commands,
        terrain: &Terrain,
        space: &str,
        view: TerrainView,
    ) -> bool {
        let observed = match terrain.observe(space, view) {
            Ok(Some(observed)) => observed,
            Ok(None) => return false,
            Err(error) => {
                self.failure = Some(error);
                return false;
            }
        };
        if view
            .screenshot(observed)
            .is_some_and(|name| !self.capture_checkpoint(commands, name))
        {
            return false;
        }
        let elapsed = self
            .checkpoint_readback
            .unwrap_or_else(|| self.started.elapsed());
        let result = self
            .terrain
            .as_mut()
            .ok_or_else(|| "missing terrain route proof".to_owned())
            .and_then(|proof| proof.record(view, observed, elapsed));
        if let Err(error) = result {
            self.failure = Some(error);
            return false;
        }
        true
    }
    fn capture(&mut self, commands: &mut Commands, name: &str) {
        self.request_screenshot(commands, name, false);
    }
    fn request_screenshot(&mut self, commands: &mut Commands, name: &str, require_variation: bool) {
        let path = self.directory.join(format!("{name}.png"));
        let event = match self.step {
            Step::TerrainStartup => Some("instrumented coarse terrain readback"),
            Step::Spawn => Some("authored spawn readback"),
            _ => None,
        };
        self.pending += 1;
        crate::main_view::screenshot(commands).observe(
            move |image: On<ScreenshotCaptured>, mut route: ResMut<Route>| {
                let elapsed = route.started.elapsed();
                let result = image
                    .image
                    .clone()
                    .try_into_dynamic()
                    .map_err(|e| e.to_string())
                    .and_then(|image| {
                        let rgb = image.to_rgb8();
                        if require_variation && !contains_pixel_variation(rgb.as_raw()) {
                            // The render target may still contain only the clear color
                            // after meshes and their draw pipelines have been prepared.
                            return Ok(());
                        }
                        rgb.save(&path).map_err(|e| e.to_string())?;
                        if require_variation {
                            route.checkpoint_readback = Some(elapsed);
                        }
                        if let Some(event) = event {
                            info!("{event} {:.3} ms", elapsed.as_secs_f64() * 1000.);
                        }
                        Ok(())
                    });
                if let Err(e) = result {
                    route.failure = Some(format!("{}: {e}", path.display()));
                }
                route.pending -= 1;
            },
        );
    }
}

pub(crate) fn contains_pixel_variation(rgb: &[u8]) -> bool {
    let Some((first, rest)) = rgb.as_chunks::<3>().0.split_first() else {
        return false;
    };
    rest.iter().any(|pixel| pixel != first)
}

#[expect(
    clippy::too_many_arguments,
    reason = "Route drives motion and environment independently of streaming"
)]
pub fn drive(
    mut commands: Commands,
    route: Option<ResMut<Route>>,
    index: Res<SceneIndex>,
    mut pilot: ResMut<Pilot>,
    stream: Res<Stream>,
    mut textures: ResMut<crate::texture::TextureStream>,
    mut geometry: Geometry,
    mut terrain: Terrain,
    mut motion: ResMut<Motion>,
    mut environment: ResMut<EnvironmentControls>,
    lights: Query<(&DirectionalLight, &RenderLayers), With<AuthoredShadows>>,
    mut exit: MessageWriter<AppExit>,
) {
    let Some(mut r) = route else { return };
    if let Some(e) = r.failure.take() {
        error!("route: {e}");
        exit.write(AppExit::error());
        return;
    }
    if r.started.elapsed() > Duration::from_secs(120) {
        error!("route timed out at {:?}", r.step);
        exit.write(AppExit::error());
        return;
    }
    let spawn = &index.0.spawn.space;
    let Some((portal, (source, destination))) = index
        .portals(spawn)
        .find_map(|p| p.endpoints(spawn).map(|ends| (p, ends)))
    else {
        error!("route needs a portal in the spawn space");
        exit.write(AppExit::error());
        return;
    };
    let target = &destination.space;
    let local = |frame: Transform, x: f32, z: f32, yaw: f32| {
        Transform::from_translation(frame.transform_point(Vec3::new(x, 0.05, z)))
            .with_rotation(frame.rotation * Quat::from_rotation_y(yaw))
    };
    let src = transform(source.pose);
    let dst = transform(destination.pose);
    let solid_frame_point = (0..2)
        .find(|&i| portal.half_size[i] < portal.frame_half_size[i])
        .map(|i| {
            let mut local = Vec3::ZERO;
            local[i] = (portal.half_size[i] + portal.frame_half_size[i]) * 0.5;
            local
        });
    r.frames += 1;
    let portal_lab = index.0.id == "portal-lab";
    if portal_lab && r.step == Step::Spawn && r.frames == 1 && r.terrain.is_none() {
        // Leave fine disabled only until the early coarse readback has arrived.
        if let Err(error) = terrain.set_view(Some(TerrainView::StartupReady)) {
            r.failure = Some(error);
            return;
        }
        let proofs = MeshProof::new(&index.0, &r.directory).and_then(|geometry| {
            TerrainProof::new(&r.directory)
                .map(|terrain| (geometry, terrain))
                .map_err(|error| error.to_string())
        });
        match proofs {
            Ok((geometry, terrain)) => {
                r.geometry = Some(geometry);
                r.terrain = Some(terrain);
            }
            Err(error) => {
                r.failure = Some(error);
                return;
            }
        }
    }
    if r.step == Step::Spawn && stream.ready(spawn) {
        let elapsed = r.started.elapsed();
        if let Some(proof) = r.terrain.as_mut()
            && !proof.started
        {
            let view = TerrainView::StartupReady;
            let result = terrain.observe(spawn, view).and_then(|observed| {
                let observed = observed.ok_or("ready courtyard has incomplete coarse bindings")?;
                proof.record(view, observed, elapsed)
            });
            if let Err(error) = result {
                r.failure = Some(error);
                return;
            }
            info!(
                "first coarse terrain ready {:.3} ms",
                elapsed.as_secs_f64() * 1000.
            );
            motion.0 = Some(TerrainView::camera());
            r.next(Step::TerrainStartup);
            return;
        }
    }
    let geometry_settled = !portal_lab || (geometry.settled() && terrain.settled());
    // Each attempt must independently stop on the source side at the clamp,
    // even if an earlier attempt already incremented the blocked counter.
    if r.frames == 1 && matches!(r.step, Step::Warm | Step::FrameHold | Step::ClosedHold) {
        let signed_distance = (src.rotation * Vec3::Z)
            .dot(Vec3::from_array(pilot.pose.translation) - src.translation);
        if pilot.space != *spawn
            || pilot.blocked != r.before_hold + 1
            || (signed_distance - HOLD_DISTANCE).abs() > 1e-4
        {
            r.failure = Some(format!(
                "{:?}: expected one hold in {spawn} at {HOLD_DISTANCE} m, got space={} blocked={} previous={} distance={signed_distance}",
                r.step, pilot.space, pilot.blocked, r.before_hold
            ));
            return;
        }
    }
    let has_shadow_state = |enabled| {
        let room = stream.layers(spawn);
        lights
            .iter()
            .any(|(light, layers)| layers.intersects(&room) && light.shadow_maps_enabled == enabled)
    };
    if let Some(checkpoint) = r.step.environment_checkpoint() {
        // Keep controls and the camera fixed through the readback. A light flag
        // update in the main world precedes the corresponding GPU frame.
        if r.frames >= 35
            && stream.ready(spawn)
            && textures.settled()
            && geometry_settled
            && has_shadow_state(checkpoint.shadow_override.unwrap_or(true))
            && r.capture_checkpoint(&mut commands, checkpoint.screenshot)
        {
            r.next_environment(checkpoint.next, &mut motion, &mut environment);
        }
        return;
    }
    // Poses are deterministic. Waits use observed residency, publication and
    // GPU readback. Each screenshot follows several presented frames at rest.
    match r.step {
        Step::Spawn
            if stream.ready(spawn) && textures.settled() && geometry_settled && r.frames >= 35 =>
        {
            if r.geometry_progress(|proof| proof.start(&stream, &geometry))
                && r.capture_checkpoint(&mut commands, "01-spawn")
            {
                r.next(Step::Request);
            }
        }
        Step::TerrainStartup if r.frames >= 3 && stream.ready(spawn) => {
            if r.terrain_checkpoint(&mut commands, &terrain, spawn, TerrainView::StartupReadback) {
                if let Err(error) = terrain.set_view(None) {
                    r.failure = Some(error);
                    return;
                }
                motion.0 = Some(transform(index.0.spawn.pose));
                r.next(Step::Spawn);
            }
        }
        Step::Request => {
            motion.0 = Some(local(src, 0., 4., 0.));
            r.next(Step::Cancel);
        }
        Step::Cancel => {
            pilot.open = false;
            if stream.loading().is_none() && stream.discarded > 0 {
                r.next(Step::LateApproach);
            }
        }
        Step::LateApproach => {
            pilot.open = true;
            motion.0 = Some(local(src, 0., 0.04, 0.));
            r.next(Step::LateCross);
        }
        Step::LateCross => {
            r.before_hold = pilot.blocked;
            // advance() runs before collection of the outstanding destination job.
            motion.0 = Some(local(src, 0., -0.2, 0.));
            r.next(Step::Warm);
        }
        Step::Warm if stream.ready(target) => {
            if let Some(point) = solid_frame_point {
                motion.0 = Some(
                    Transform::from_translation(src.transform_point(point + Vec3::Z * 0.04))
                        .with_rotation(src.rotation),
                );
                r.next(Step::FrameCross);
            } else {
                motion.0 = Some(local(src, -0.65, 3.2, 0.));
                r.next(Step::Left);
            }
        }
        Step::FrameCross => {
            r.before_hold = pilot.blocked;
            let Some(point) = solid_frame_point else {
                r.failure = Some("frame changed during route".into());
                return;
            };
            motion.0 = Some(
                Transform::from_translation(src.transform_point(point - Vec3::Z * 0.2))
                    .with_rotation(src.rotation),
            );
            r.next(Step::FrameHold);
        }
        Step::FrameHold => {
            motion.0 = Some(local(src, -0.65, 3.2, 0.));
            r.next(Step::Left);
        }
        Step::Left if r.frames >= 50 && geometry_settled => {
            r.capture(&mut commands, "02-left");
            r.next(Step::Right);
        }
        Step::Right => {
            if r.frames > 1 {
                motion.0 = Some(local(src, 0.65, 3.2, 0.));
            }
            if r.frames >= 45 && geometry_settled {
                r.capture(&mut commands, "03-right");
                r.next(Step::Oblique);
            }
        }
        Step::Oblique => {
            if r.frames > 1 {
                motion.0 = Some(local(src, 1.3, 2.4, 0.48));
            }
            if r.frames >= 20 && geometry_settled {
                r.capture(&mut commands, "04-oblique");
                r.next(Step::Near);
            }
        }
        Step::Near => {
            if r.frames > 1 {
                motion.0 = Some(local(src, 0., 0.015, 0.));
            }
            if r.frames >= 20 && geometry_settled {
                r.capture(&mut commands, "05-inside-main-near");
                r.next(Step::NearOblique);
            }
        }
        Step::NearOblique => {
            if r.frames > 1 {
                motion.0 = Some(local(src, 0.3, 0.015, 0.35));
            }
            if r.frames >= 20 && geometry_settled {
                r.capture(&mut commands, "06-near-oblique");
                r.next(Step::Cross);
            }
        }
        Step::Cross => {
            motion.0 = Some(local(src, 0.3, -0.32, 0.35));
            r.next(Step::Inside);
        }
        Step::Inside if pilot.space == *target && r.frames >= 25 && geometry_settled => {
            r.capture(&mut commands, "07-crossed");
            r.next(Step::Far);
        }
        Step::Far => {
            if r.frames > 1 {
                motion.0 = Some(local(dst, 0., PREFETCH_DISTANCE + 1., 0.));
            }
            if r.frames >= 35
                && !stream.resident_names().any(|s| s == spawn)
                && geometry_settled
                && r.geometry_progress(|proof| proof.released(&stream, &geometry))
            {
                r.capture(&mut commands, "08-released");
                r.next(Step::ReturnApproach);
            }
        }
        Step::ReturnApproach => {
            if r.frames > 1 {
                motion.0 = Some(local(dst, 0., 2.0, 0.));
            }
            if r.frames >= 35
                && stream.ready(spawn)
                && geometry_settled
                && r.geometry_progress(|proof| proof.reload(&stream, &geometry))
            {
                r.capture(&mut commands, "09-reverse");
                r.next(Step::ReturnCross);
            }
        }
        Step::ReturnCross => {
            motion.0 = Some(local(dst, 0., -0.24, 0.));
            r.next(Step::CompareOpen);
        }
        Step::CompareOpen if pilot.space == *spawn => {
            motion.0 = Some(local(src, 0., 3., 0.));
            if r.frames >= 125
                && stream.ready(target)
                && geometry_settled
                && r.geometry_progress(|proof| proof.open(&stream, &geometry))
            {
                r.capture(&mut commands, "10-open");
                r.next(Step::Closed);
            }
        }
        Step::Closed if pilot.space == *spawn => {
            pilot.open = false;
            motion.0 = Some(local(src, 0., 3., 0.));
            if r.frames >= 125 && !stream.resident_names().any(|s| s == target) && geometry_settled
            {
                r.capture(&mut commands, "11-closed");
                r.next(if stream.first_texture(spawn).is_none() {
                    Step::ClosedCross
                } else {
                    Step::TextureNear
                });
            }
        }
        Step::TextureNear
        | Step::TextureFar
        | Step::TextureApproach
        | Step::TextureHide
        | Step::TextureRequest
        | Step::TextureCancel
        | Step::TextureRetry => {
            let Some((slot, bounds)) = stream.first_texture(spawn) else {
                r.failure = Some("texture probe lost its active placement".into());
                return;
            };
            // Use the actual bounds of a textured placement in the closed room.
            // Keep both probes on the source side of the portal.
            let axis = src.rotation * Vec3::Z;
            let far = matches!(r.step, Step::TextureFar | Step::TextureHide);
            let away = matches!(r.step, Step::TextureHide | Step::TextureCancel);
            let up = src.rotation * Vec3::Y;
            // Raise the distant eye above the room perimeter so it still sees the placement.
            let axis = if far {
                (axis + up * 0.65).normalize()
            } else {
                axis
            };
            let distance = bounds.radius.max(0.1) * if far { 45. } else { 2.5 };
            let position = bounds.center + axis * distance;
            motion.0 = Some(
                Transform::from_translation(position)
                    .looking_to(if away { axis } else { -axis }, up),
            );
            match r.step {
                Step::TextureNear if r.frames >= 8 && textures.settled() && geometry_settled => {
                    r.capture(&mut commands, "12-texture-near");
                    r.next(Step::TextureFar);
                }
                Step::TextureFar if r.frames >= 8 && textures.settled() && geometry_settled => {
                    r.capture(&mut commands, "13-texture-far");
                    r.next(Step::TextureApproach);
                }
                Step::TextureApproach if r.frames >= 8 && textures.settled() => {
                    r.next(Step::TextureHide);
                }
                Step::TextureHide => {
                    // The route needs a genuinely cold read to exercise cancellation.
                    textures.discard_unused(slot);
                    if r.frames >= 2 && textures.released(slot) {
                        r.next(Step::TextureRequest);
                    }
                }
                Step::TextureRequest => r.next(Step::TextureCancel),
                Step::TextureCancel if r.frames >= 2 && textures.settled() => {
                    r.next(Step::TextureRetry)
                }
                Step::TextureRetry if r.frames >= 8 && textures.settled() => {
                    r.next(Step::TextureRestore)
                }
                _ => {}
            }
        }
        Step::TextureRestore => {
            motion.0 = Some(local(src, 0., 3., 0.));
            r.next(Step::ClosedCross);
        }
        Step::ClosedCross => {
            r.before_hold = pilot.blocked;
            motion.0 = Some(local(src, 0., -0.3, 0.));
            r.next(Step::ClosedHold);
        }
        Step::ClosedHold => {
            // Portal Lab requires these proof cameras even if its light fails to publish.
            if portal_lab {
                r.next_environment(Step::WaterPhaseZero, &mut motion, &mut environment);
            } else {
                r.next(Step::Finish);
            }
        }
        Step::RestoreShadows if stream.ready(spawn) && has_shadow_state(true) => {
            r.next(Step::MeshNear);
        }
        Step::MeshNear | Step::MeshCulled | Step::MeshFar => {
            if !stream.ready(spawn) {
                r.failure = Some("courtyard lost readiness while changing mesh LOD".into());
                return;
            }
            let (view, screenshot, next) = match r.step {
                Step::MeshNear => (MeshView::Near, Some("18-mesh-near"), Step::MeshCulled),
                Step::MeshCulled => (MeshView::Culled, None, Step::MeshFar),
                Step::MeshFar => (MeshView::Far, Some("19-mesh-far"), Step::TerrainMixed),
                _ => unreachable!(),
            };
            if r.frames == 1 {
                match view.camera(&stream, &geometry) {
                    Ok(eye) => motion.0 = Some(eye),
                    Err(error) => r.failure = Some(error),
                }
            } else if r.frames >= 12
                && textures.settled()
                && geometry_settled
                && r.geometry_progress(|proof| proof.checkpoint(&stream, &geometry, view, false))
                && screenshot.is_none_or(|name| r.capture_checkpoint(&mut commands, name))
                && r.geometry_progress(|proof| proof.checkpoint(&stream, &geometry, view, true))
            {
                r.next(next);
            }
        }
        Step::TerrainMixed | Step::TerrainFine | Step::TerrainDowngrade => {
            if !stream.ready(spawn) {
                r.failure = Some("courtyard lost readiness while changing terrain LOD".into());
                return;
            }
            let (view, next) = match r.step {
                Step::TerrainMixed => (TerrainView::Mixed, Step::TerrainFine),
                Step::TerrainFine => (TerrainView::Fine, Step::TerrainDowngrade),
                Step::TerrainDowngrade => (TerrainView::Downgrade, Step::Finish),
                _ => unreachable!(),
            };
            if r.frames == 1 {
                if view == TerrainView::Mixed {
                    motion.0 = Some(TerrainView::camera());
                }
                if let Err(error) = terrain.set_view(Some(view)) {
                    r.failure = Some(error);
                }
            } else if r.frames >= 12
                && textures.settled()
                && geometry_settled
                && r.terrain_checkpoint(&mut commands, &terrain, spawn, view)
            {
                r.next(next);
            }
        }
        Step::Finish
            if r.pending == 0 && r.frames >= 3 && textures.settled() && geometry_settled =>
        {
            if pilot.crossings != 2 || pilot.space != *spawn || stream.resident_names().count() != 1
            {
                error!("route invariants failed");
                exit.write(AppExit::error());
            } else if let Err(err) = r
                .trace
                .flush()
                .and_then(|_| r.diagnostics.flush())
                .and_then(|_| textures.flush())
                .and_then(|_| geometry.flush())
                .and_then(|_| terrain.flush())
                .and_then(|_| r.terrain.as_mut().map_or(Ok(()), TerrainProof::flush))
            {
                error!("route output: {err}");
                exit.write(AppExit::error());
            } else {
                info!(
                    "route passed: two crossings, late and closed holds, stale completion and release"
                );
                exit.write(AppExit::Success);
            }
        }
        _ => {}
    }
}

pub fn record(
    route: Option<ResMut<Route>>,
    pilot: Res<Pilot>,
    stream: Res<Stream>,
    surface: Res<Surface>,
    store: Res<DiagnosticsStore>,
) {
    let Some(mut r) = route else { return };
    let now = Instant::now();
    let ms = (now - r.started).as_secs_f64() * 1000.;
    let dt = (now - r.last_frame).as_secs_f64() * 1000.;
    r.last_frame = now;
    let step = r.step;
    let [x, y, z] = pilot.pose.translation;
    let [qx, qy, qz, qw] = pilot.pose.rotation;
    let resident = stream.resident_names().collect::<Vec<_>>().join("|");
    let result = writeln!(
        r.trace,
        "{ms:.3},{dt:.3},{step:?},{},{x},{y},{z},{qx},{qy},{qz},{qw},{},{},{resident},{},{},{},{},{}",
        pilot.space,
        pilot.open,
        surface.active,
        stream.loading().unwrap_or(""),
        stream.requested,
        stream.discarded,
        pilot.crossings,
        pilot.blocked
    );
    if let Err(e) = result {
        r.failure = Some(e.to_string());
    }
    for d in store.iter() {
        let path = d.path();
        if !path.as_str().ends_with("/elapsed_gpu") && !path.as_str().ends_with("/elapsed_cpu") {
            continue;
        }
        if let Some(m) = d.measurement()
            && r.previous_sample.get(path) != Some(&m.time)
        {
            r.previous_sample.insert(path.clone(), m.time);
            if let Err(e) = writeln!(r.diagnostics, "{ms:.3},{step:?},{path},{:.6}", m.value) {
                r.failure = Some(e.to_string());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use mundus_vfs::Vfs;
    use mundus_world::WorldIndex;

    use super::*;
    use crate::texture::{Budgets, TextureStream};

    #[test]
    fn route_startup_proof_rejects_a_clear_only_frame() {
        assert!(!contains_pixel_variation(&[]));
        assert!(!contains_pixel_variation(&[17, 32, 55, 17, 32, 55]));
        assert!(contains_pixel_variation(&[17, 32, 55, 17, 33, 55]));
    }

    #[test]
    fn environment_route_changes_one_control_per_capture_pair() {
        let water_zero = Step::WaterPhaseZero.environment_checkpoint().unwrap();
        let water_shifted = water_zero.next.environment_checkpoint().unwrap();
        assert_eq!(water_zero.eye, water_shifted.eye);
        assert_eq!(water_zero.target, water_shifted.target);
        assert_eq!(water_zero.scripted_seconds, 0.0);
        assert_ne!(water_zero.scripted_seconds, water_shifted.scripted_seconds);
        assert_eq!(water_zero.shadow_override, None);
        assert_eq!(water_shifted.shadow_override, None);

        let garden_shadows = water_shifted.next.environment_checkpoint().unwrap();
        let garden_no_shadows = garden_shadows.next.environment_checkpoint().unwrap();
        assert_eq!(garden_shadows.eye, garden_no_shadows.eye);
        assert_eq!(garden_shadows.target, garden_no_shadows.target);
        assert_eq!(garden_shadows.scripted_seconds, 0.0);
        assert_eq!(garden_no_shadows.scripted_seconds, 0.0);
        assert_eq!(garden_shadows.shadow_override, None);
        assert_eq!(garden_no_shadows.shadow_override, Some(false));
        assert_eq!(garden_no_shadows.next, Step::RestoreShadows);
    }

    #[test]
    fn portal_lab_requires_environment_checkpoints_without_an_authored_light() {
        let index = Arc::new(
            WorldIndex::from_bytes(include_bytes!(
                "../../../data/portal-lab/world/portal-lab/index.json"
            ))
            .unwrap(),
        );
        let spawn = index.spawn.space.clone();
        let (source, _) = index.portals[0].endpoints(&spawn).unwrap();
        let held = transform(source.pose);
        let pilot = Pilot {
            space: spawn,
            pose: crate::pose(held.with_translation(held.transform_point(Vec3::Z * HOLD_DISTANCE))),
            open: false,
            crossings: 2,
            blocked: 1,
        };
        let dir = tempfile::tempdir().unwrap();
        let mut route = Route::new(dir.path().to_owned()).unwrap();
        route.next(Step::ClosedHold);
        let vfs = Arc::new(Vfs::new(vec![]));
        let textures = TextureStream::new(
            vfs.clone(),
            &index.textures,
            Budgets::default(),
            true,
            Duration::ZERO,
            None,
        )
        .unwrap();
        let mut app = App::new();
        app.insert_resource(route)
            .insert_resource(SceneIndex::new(crate::test_content::portal_world(index)))
            .insert_resource(pilot)
            .insert_resource(Stream::new(vfs, Duration::ZERO))
            .insert_resource(textures)
            .init_resource::<EnvironmentControls>()
            .init_resource::<Motion>()
            .add_systems(Update, drive);

        app.update();
        assert_eq!(app.world().resource::<Route>().step, Step::WaterPhaseZero);
        assert_eq!(app.should_exit(), None);

        app.world_mut().resource_mut::<Route>().started = Instant::now() - Duration::from_secs(121);
        app.update();
        assert_eq!(app.should_exit(), Some(AppExit::error()));
    }
}
