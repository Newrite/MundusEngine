use std::{
    error::Error,
    f64::consts::PI,
    fs::{self, File},
    io::{self, BufWriter, Write},
    num::NonZeroU16,
    path::{Path, PathBuf},
    str::FromStr,
    sync::Arc,
    time::{Duration, Instant},
};

use bevy::{
    app::AppExit,
    diagnostic::FrameCount,
    prelude::*,
    render::{
        render_resource::TextureFormat,
        view::screenshot::{Capturing, ScreenshotCaptured},
    },
    tasks::{AsyncComputeTaskPool, Task, block_on, poll_once},
    time::Real,
};
use mundus_vfs::Vfs;
use mundus_world::{NativeWorld, Pose, Space, SpaceScene, TerrainLayout, WorldRepresentation};

use crate::{
    Pilot,
    portal::Motion,
    pose,
    render::MainEye,
    stream::{MissingPlacementPages, PlacementCoverageBlocker, Stream},
    terrain::TerrainStream,
};

#[cfg(not(target_arch = "wasm32"))]
mod focus;
mod sun;
pub(crate) use sun::drive_sun;

const DEFAULT_LAPS: NonZeroU16 = NonZeroU16::new(2).unwrap();
const DEFAULT_SPEED: f32 = 8.0;
const RETURN_SPEED_MULTIPLIER: f32 = 1.25;
const LEGACY_VERTICAL: f32 = -1.6;
const SWEEP_PITCH_DEGREES: f64 = -12.0;
const SWEEP_PITCH_AMPLITUDE: f64 = 8.0;
const SWEEP_YAW_AMPLITUDE: f64 = 55.0;
const SWEEP_MAX_RISE: f32 = 40.0;
const STALL_TIMEOUT: Duration = Duration::from_secs(60);
const STANDING_HOLD: Duration = Duration::from_secs(8);
const STARTUP_TURN_HOLD: Duration = Duration::from_secs(3);
const SNAP_HOLDS: u32 = 6;
pub(crate) const RECEIVER_FIXTURE_ENV: &str = "MUNDUS_C3_RECEIVER_FIXTURE";

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReceiverFixture {
    version: u32,
    space: String,
    eye: [f32; 3],
    pub(crate) receiver: [f32; 3],
    pub(crate) control: [f32; 3],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    material_witness: Option<crate::startup_coverage::MaterialWitness>,
}

impl ReceiverFixture {
    fn read(path: &Path, space: &Space) -> Result<Self, Box<dyn Error>> {
        let fixture: Self = serde_json::from_slice(&fs::read(path)?)?;
        if fixture.version != 1 || fixture.space != space.id {
            return Err(
                "C3 receiver fixture requires version 1 and the mounted flight space".into(),
            );
        }
        if [fixture.eye, fixture.receiver, fixture.control]
            .into_iter()
            .any(|point| !Vec3::from_array(point).is_finite() || !space.bounds.contains(point))
            || fixture.receiver == fixture.control
            || (Vec3::from_array(fixture.receiver) - Vec3::from_array(fixture.eye))
                .cross(Vec3::Y)
                .try_normalize()
                .is_none()
        {
            return Err(
                "C3 receiver fixture needs distinct finite points and a nonvertical eye".into(),
            );
        }
        if let Some(witness) = &fixture.material_witness
            && witness.placement.is_empty()
        {
            return Err("material witness requires a placement ID".into());
        }
        Ok(fixture)
    }

    fn camera(&self) -> Transform {
        Transform::from_translation(self.eye.into()).looking_at(self.receiver.into(), Vec3::Y)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct FlightPitch {
    degrees: f64,
    horizontal: f32,
    vertical: f32,
}

impl FlightPitch {
    fn from_degrees(degrees: f64) -> Self {
        let (vertical, horizontal) = degrees.to_radians().sin_cos();
        Self {
            degrees,
            horizontal: horizontal as f32,
            vertical: vertical as f32,
        }
    }
}

impl Default for FlightPitch {
    fn default() -> Self {
        Self {
            degrees: f64::from(LEGACY_VERTICAL).atan().to_degrees(),
            horizontal: 1.0,
            vertical: LEGACY_VERTICAL,
        }
    }
}

impl FromStr for FlightPitch {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        const INVALID: &str =
            "--flight-pitch must be finite and strictly between -90 and 90 degrees";
        let degrees: f64 = text.parse().map_err(|_| INVALID)?;
        if !(-90.0 < degrees && degrees < 90.0) {
            return Err(INVALID);
        }
        Ok(Self::from_degrees(degrees))
    }
}

#[derive(Clone, Copy)]
pub(crate) struct FlightWestHold(Duration);

impl FromStr for FlightWestHold {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        const INVALID: &str = "--flight-west-hold-seconds must be between 8 and 59 seconds";
        let seconds = text.parse().map_err(|_| INVALID)?;
        if !(STANDING_HOLD.as_secs()..STALL_TIMEOUT.as_secs()).contains(&seconds) {
            return Err(INVALID);
        }
        Ok(Self(Duration::from_secs(seconds)))
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum FlightProfile {
    #[default]
    Straight,
    Sweep,
    ValleyStill,
    SeaStill,
    SnapTurn,
    StartupTurn,
}

impl FromStr for FlightProfile {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "straight" => Ok(Self::Straight),
            "sweep" => Ok(Self::Sweep),
            "valley-still" => Ok(Self::ValleyStill),
            "sea-still" => Ok(Self::SeaStill),
            "snap-turn" => Ok(Self::SnapTurn),
            "startup-turn" => Ok(Self::StartupTurn),
            _ => Err(
                "--flight-profile must be straight, sweep, valley-still, sea-still, snap-turn or startup-turn",
            ),
        }
    }
}

impl FlightProfile {
    pub(crate) fn is_standing(self) -> bool {
        matches!(
            self,
            Self::ValleyStill | Self::SeaStill | Self::SnapTurn | Self::StartupTurn
        )
    }

    fn hold(self, number: u32) -> Option<StandingHold> {
        let direction = match self {
            Self::ValleyStill | Self::StartupTurn if number == 1 => Leg(2),
            Self::SeaStill if number == 1 => Leg(1),
            Self::StartupTurn if number == 2 => Leg(1),
            Self::SnapTurn if (1..=SNAP_HOLDS).contains(&number) => {
                if number.is_multiple_of(2) {
                    Leg(1)
                } else {
                    Leg(2)
                }
            }
            _ => return None,
        };
        Some(StandingHold {
            number,
            direction,
            start: None,
        })
    }

    pub(crate) fn with_pitch(self, pitch: Option<FlightPitch>) -> FlightCamera {
        let pitch = pitch.unwrap_or_else(|| match self {
            Self::Straight => FlightPitch::default(),
            Self::Sweep => FlightPitch::from_degrees(SWEEP_PITCH_DEGREES),
            Self::ValleyStill | Self::SeaStill | Self::SnapTurn | Self::StartupTurn => {
                FlightPitch::from_degrees(-4.0)
            }
        });
        FlightCamera {
            profile: self,
            pitch,
            altitude: None,
            sweep_rise: None,
            span: None,
            west_hold: None,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct FlightCamera {
    profile: FlightProfile,
    pitch: FlightPitch,
    altitude: Option<f32>,
    sweep_rise: Option<f32>,
    span: Option<f64>,
    west_hold: Option<FlightWestHold>,
}

impl FlightCamera {
    pub(crate) fn with_west_hold(mut self, west_hold: Option<FlightWestHold>) -> Self {
        self.west_hold = west_hold;
        self
    }

    fn hold_duration(self, direction: Leg, standard: Duration) -> Duration {
        match self.west_hold {
            Some(hold) if self.profile == FlightProfile::SnapTurn && !direction.east() => hold.0,
            _ => standard,
        }
    }

    pub(crate) fn with_height(mut self, altitude: Option<f32>, sweep_rise: Option<f32>) -> Self {
        self.altitude = altitude;
        self.sweep_rise = sweep_rise;
        self
    }

    pub(crate) fn with_span(mut self, span: Option<f64>) -> Self {
        self.span = span;
        self
    }
}

#[derive(Clone, Copy, Debug)]
struct Leg(u32);

impl Leg {
    fn east(self) -> bool {
        self.0 % 2 == 1
    }

    fn direction(self) -> &'static str {
        if self.east() { "east" } else { "west" }
    }

    fn sign(self) -> f32 {
        if self.east() { 1.0 } else { -1.0 }
    }

    fn speed(self, outbound: f32) -> f32 {
        if self.east() {
            outbound
        } else {
            outbound * RETURN_SPEED_MULTIPLIER
        }
    }
}

struct FlightPath {
    west: Vec3,
    east: f32,
    max_step: f32,
    sweep_top: f32,
}

impl FlightPath {
    fn new(
        space: &Space,
        layout: TerrainLayout,
        camera: FlightCamera,
    ) -> Result<Self, &'static str> {
        const INVALID_PATH: &str = "terrain flight needs at least eight terrain columns and five rows inside the spawn space";
        let [columns, rows] = layout.page_counts();
        if columns < 8 || rows < 5 {
            return Err(INVALID_PATH);
        }
        let page_center = |column| {
            let [min, max] = layout.page_bounds([column, rows / 2])?;
            Some(Vec2::from_array(min).midpoint(Vec2::from_array(max)))
        };
        let first = page_center(3).ok_or(INVALID_PATH)?;
        let last = page_center(columns - 4).ok_or(INVALID_PATH)?;
        let page_width = layout.spacing * TerrainLayout::PAGE_CELLS as f32;
        let [min_y, max_y] = [space.bounds.min[1], space.bounds.max[1]];
        let y = camera
            .altitude
            .unwrap_or_else(|| (f32::midpoint(min_y, max_y) + page_width * 1.75).min(max_y));
        if camera.altitude.is_some() && (!y.is_finite() || !(min_y..=max_y).contains(&y)) {
            return Err(
                "--flight-altitude must be finite and inside the spawn space's vertical bounds",
            );
        }
        let rise = camera.sweep_rise.unwrap_or(SWEEP_MAX_RISE);
        if camera.sweep_rise.is_some()
            && (!rise.is_finite()
                || rise <= 0.0
                || f64::from(y) + f64::from(rise) > f64::from(max_y))
        {
            return Err(
                "--flight-sweep-rise must be positive, finite and fit below the room ceiling",
            );
        }
        let mut west = Vec3::new(first.x, y, first.y);
        let mut east = Vec3::new(last.x, y, last.y);
        if !space.bounds.contains(west.to_array())
            || !space.bounds.contains(east.to_array())
            || west.x >= east.x
        {
            return Err(INVALID_PATH);
        }
        if let Some(span) = camera.span {
            const INVALID_SPAN: &str = "--flight-span-meters must span at least one terrain page and fit within the full flight route";
            if camera.profile.is_standing() {
                return Err("--flight-span-meters requires a moving flight profile");
            }
            let (start, end) = (f64::from(west.x), f64::from(east.x));
            let page_width = f64::from(page_width);
            if !(page_width..=end - start).contains(&span) {
                return Err(INVALID_SPAN);
            }
            let middle = f64::midpoint(start, end);
            west.x = (middle - span * 0.5) as f32;
            east.x = (middle + span * 0.5) as f32;
            if f64::from(east.x) - f64::from(west.x) < page_width {
                return Err(INVALID_SPAN);
            }
        }

        Ok(Self {
            west,
            east: east.x,
            // Leave room for rounding near the edge of a large coordinate system.
            max_step: page_width * 0.45,
            sweep_top: (y + rise).min(max_y),
        })
    }

    fn eye(&self, x: f32, leg: Leg, camera: FlightCamera) -> Transform {
        let mut eye = Vec3::new(x, self.west.y, self.west.z);
        let pitch = camera.pitch;
        let direction = if camera.profile == FlightProfile::Sweep
            && self.west.x < x
            && x < self.east
        {
            let phase = PI * (f64::from(x) - f64::from(self.west.x))
                / (f64::from(self.east) - f64::from(self.west.x));
            let rise = (f64::from(self.sweep_top) - f64::from(self.west.y)) * phase.sin().powi(2);
            eye.y = (f64::from(eye.y) + rise) as f32;
            // The midpoint readback looks toward +Z on both legs.
            let (lateral, forward) =
                (-SWEEP_YAW_AMPLITUDE.to_radians() * (3.0 * phase).sin()).sin_cos();
            let amplitude = SWEEP_PITCH_AMPLITUDE.min((90.0 - pitch.degrees.abs()) * 0.5);
            let pitch = FlightPitch::from_degrees(pitch.degrees + amplitude * (4.0 * phase).sin());
            Vec3::new(
                leg.sign() * (forward as f32) * pitch.horizontal,
                pitch.vertical,
                (lateral as f32) * pitch.horizontal,
            )
        } else {
            Vec3::new(leg.sign() * pitch.horizontal, pitch.vertical, 0.0)
        };
        Transform::from_translation(eye).looking_to(direction, Vec3::Y)
    }

    fn midpoint(&self) -> f32 {
        f32::midpoint(self.west.x, self.east)
    }

    fn endpoint(&self, leg: Leg) -> f32 {
        if leg.east() { self.east } else { self.west.x }
    }

    fn step(
        &self,
        x: f32,
        leg: Leg,
        captured: bool,
        distance: f32,
        camera: FlightCamera,
    ) -> Transform {
        let target = if captured {
            self.endpoint(leg)
        } else {
            self.midpoint()
        };
        let step = distance * leg.sign();
        self.eye((x + step).clamp(x.min(target), x.max(target)), leg, camera)
    }
}

#[derive(Clone, Copy)]
enum Phase {
    Startup,
    Flying { leg: Leg, captured: bool },
    FinishingStartupCapture,
    Standing(StandingHold),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FlightEnd {
    Complete,
    Failed,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, Default)]
pub(crate) struct FlightProgress {
    pub(crate) observation: Option<FlightObservation>,
    pub(crate) end: Option<FlightEnd>,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, serde::Serialize)]
pub(crate) struct FlightObservation {
    pub(crate) row: u64,
    pub(crate) elapsed_ms: f64,
    #[serde(flatten)]
    pub(crate) segment: FlightSegment,
    pub(crate) direction: &'static str,
    pub(crate) motion: &'static str,
    pub(crate) distance_meters: f32,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, serde::Serialize)]
#[serde(tag = "segment", rename_all = "snake_case")]
pub(crate) enum FlightSegment {
    Startup,
    Flight { lap: u32, leg: u32 },
    Standing { hold: u32 },
}

#[cfg(not(target_arch = "wasm32"))]
impl FlightObservation {
    pub(crate) fn counts_for_pressure(self) -> bool {
        match self.segment {
            FlightSegment::Flight { .. } => self.motion == "accepted" && self.distance_meters > 0.0,
            FlightSegment::Standing { .. } => matches!(self.motion, "accepted" | "stationary"),
            FlightSegment::Startup => false,
        }
    }
}

#[derive(Clone, Copy)]
struct StandingHold {
    number: u32,
    direction: Leg,
    start: Option<Instant>,
}

impl StandingHold {
    fn observe_pose(
        self,
        expected: Pose,
        sample: &MotionSample,
        actual: Pose,
    ) -> Result<(), &'static str> {
        if sample.proposed == expected && actual == expected {
            return Ok(());
        }
        Err("standing camera did not render its requested fixed pose")
    }

    fn boundary(&mut self, observed: Instant, duration: Duration) -> Option<&'static str> {
        match self.start {
            None => {
                self.start = Some(observed);
                Some("hold_started")
            }
            Some(start) if observed.duration_since(start) >= duration => Some("hold_finished"),
            Some(_) => None,
        }
    }
}

impl Phase {
    fn leg(self) -> Option<Leg> {
        match self {
            Self::Startup | Self::FinishingStartupCapture | Self::Standing(_) => None,
            Self::Flying { leg, .. } => Some(leg),
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Coverage {
    required: usize,
    confirmed: usize,
}

impl Coverage {
    fn at(terrain: &TerrainStream, space: &str, eye: Vec3) -> Self {
        let (required, confirmed) = terrain.flight_coverage(space, eye).unwrap_or_default();
        Self {
            required,
            confirmed,
        }
    }

    fn ready(self) -> bool {
        self.required != 0 && self.required == self.confirmed
    }
}

struct MotionSample {
    before: Pose,
    proposed: Pose,
    coverage: Coverage,
    room_ready: bool,
    turn_ready: Option<bool>,
    turn_coverage: Option<Result<MissingPlacementPages, PlacementCoverageBlocker>>,
    placement_ready: Option<bool>,
    delta: Duration,
    speed: f32,
}

impl MotionSample {
    fn outcome(&self, phase: Phase, actual: Pose) -> &'static str {
        if matches!(phase, Phase::Startup) {
            "startup"
        } else if actual == self.proposed && actual != self.before {
            "accepted"
        } else if self.before == self.proposed && actual == self.before {
            "stationary"
        } else if actual.translation == self.before.translation
            && actual.rotation == self.proposed.rotation
            && self.proposed.translation != self.before.translation
        {
            "held"
        } else {
            "unexpected"
        }
    }
}

#[derive(Resource)]
pub(crate) struct TerrainFlightRoute {
    pub(crate) first_turn_only: bool,
    pub(crate) settled_startup_capture: bool,
    pub(crate) capture_checkpoints: bool,
    coverage_control: bool,
    path: FlightPath,
    camera: FlightCamera,
    directory: PathBuf,
    trace: BufWriter<File>,
    #[cfg(not(target_arch = "wasm32"))]
    focus: focus::Trace,
    turn_coverage: Option<BufWriter<File>>,
    events: BufWriter<File>,
    standing_events: Option<BufWriter<File>>,
    sun_motion: Option<sun::FlightSunMotion>,
    standing_hold: Duration,
    standing_depth_after: Duration,
    receiver_fixture: Option<ReceiverFixture>,
    space: String,
    phase: Phase,
    end: Option<FlightEnd>,
    #[cfg(not(target_arch = "wasm32"))]
    last_observation: Option<FlightObservation>,
    legs: u32,
    speed: f32,
    started: Instant,
    last_frame: Option<Instant>,
    recorded_rows: u64,
    first_return_row: Option<u64>,
    last_progress: Instant,
    startup_ready: Option<Duration>,
    startup_capture_frames: u8,
    capture_pending: bool,
    screenshot_save: Option<Task<Result<(), String>>>,
    sample: Option<MotionSample>,
    failure: Option<String>,
    target_image: Option<(
        Arc<crate::startup_coverage::ShotTicket>,
        Entity,
        Image,
        Duration,
    )>,
    coarse_save: Option<Task<Result<(), String>>>,
}

impl TerrainFlightRoute {
    #[expect(
        clippy::too_many_arguments,
        reason = "The scripted route records its layout and coverage control at construction"
    )]
    pub(crate) fn new(
        directory: &Path,
        vfs: &Vfs,
        index: &NativeWorld,
        laps: Option<NonZeroU16>,
        speed: Option<f32>,
        camera: FlightCamera,
        started: Instant,
        coverage_control: bool,
    ) -> Result<Self, Box<dyn Error>> {
        let speed = speed.unwrap_or(DEFAULT_SPEED);
        if speed <= 0.0 || !(speed * RETURN_SPEED_MULTIPLIER).is_finite() {
            return Err("--flight-speed must be positive and finite in both directions".into());
        }
        if coverage_control && index.representation != WorldRepresentation::Cooked {
            return Err("--flight-coverage-control requires a cooked world".into());
        }
        let layout_started = Instant::now();
        let space = index
            .space(&index.spawn.space)
            .ok_or("terrain flight spawn space is missing")?;
        let scene = SpaceScene::from_bytes(&vfs.read(&space.scene)?)?;
        let layout = scene
            .terrain_pages
            .or_else(|| scene.terrain.as_ref().map(TerrainLayout::from))
            .ok_or("terrain flight spawn space needs terrain")?;
        let path = FlightPath::new(space, layout, camera)?;
        let receiver_fixture = if let Some(path) = std::env::var_os(RECEIVER_FIXTURE_ENV) {
            if camera.profile != FlightProfile::ValleyStill {
                return Err("C3 receiver fixture requires the valley-still terrain route".into());
            }
            Some(ReceiverFixture::read(Path::new(&path), space)?)
        } else {
            None
        };
        let layout_prepare_ms = ms(layout_started.elapsed());
        fs::create_dir_all(directory)?;
        let mut setup = serde_json::json!({
            "pitch_degrees": camera.pitch.degrees,
            "layout_prepare_ms": layout_prepare_ms,
            "coverage_control": coverage_control,
            "west_endpoint": path.west.to_array(),
            "east_endpoint": [path.east, path.west.y, path.west.z],
            "span_meters": f64::from(path.east) - f64::from(path.west.x),
        });
        if let Some(span) = camera.span {
            setup["requested_span_meters"] = serde_json::json!(span);
        }
        let profile_name = match camera.profile {
            FlightProfile::Straight => None,
            FlightProfile::Sweep => Some("sweep"),
            FlightProfile::ValleyStill => Some("valley-still"),
            FlightProfile::SeaStill => Some("sea-still"),
            FlightProfile::SnapTurn => Some("snap-turn"),
            FlightProfile::StartupTurn => Some("startup-turn"),
        };
        if let Some(name) = profile_name {
            setup["profile"] = serde_json::json!(name);
        }
        if let Some(fixture) = &receiver_fixture {
            setup["receiver_fixture"] = serde_json::to_value(fixture)?;
            setup["receiver_fixture_pose"] = serde_json::to_value(pose(fixture.camera()))?;
        }
        let (standing_hold, standing_depth_after) =
            if let Some(seconds) = std::env::var_os("MUNDUS_STATIC_SUN_OPTICAL_HOLD_SECONDS") {
                let seconds: u64 = seconds
                    .to_str()
                    .ok_or("invalid optical hold seconds")?
                    .parse()?;
                if camera.profile != FlightProfile::ValleyStill || !(16..=120).contains(&seconds) {
                    return Err(
                        "the optical proof hold requires valley-still and 16–120 seconds".into(),
                    );
                }
                (
                    Duration::from_secs(seconds),
                    Duration::from_secs(seconds - 6),
                )
            } else if camera.profile == FlightProfile::StartupTurn {
                setup["turn_yaw_degrees"] = serde_json::json!(180);
                setup["post_turn_hold_seconds"] = serde_json::json!(STARTUP_TURN_HOLD.as_secs());
                (STARTUP_TURN_HOLD, Duration::ZERO)
            } else {
                (STANDING_HOLD, Duration::from_secs(4))
            };
        let standing_events = if camera.profile.is_standing() {
            setup["hold_seconds"] = serde_json::json!(standing_hold.as_secs());
            if let Some(hold) = camera.west_hold {
                setup["west_hold_seconds"] = serde_json::json!(hold.0.as_secs());
            }
            if standing_hold != STANDING_HOLD && camera.profile != FlightProfile::StartupTurn {
                setup["depth_capture_after_seconds"] =
                    serde_json::json!(standing_depth_after.as_secs());
            }
            let mut file = BufWriter::new(File::create(directory.join("standing_events.csv"))?);
            writeln!(file, "flight_row,elapsed_ms,event,hold,direction,cut")?;
            Some(file)
        } else {
            None
        };
        if let Some(altitude) = camera.altitude {
            setup["altitude_meters"] = serde_json::json!(altitude);
        }
        if let Some(rise) = camera.sweep_rise {
            setup["sweep_rise_meters"] = serde_json::json!(rise);
        }
        fs::write(
            directory.join("flight_setup.json"),
            serde_json::to_vec_pretty(&setup)?,
        )?;
        let mut trace = BufWriter::new(File::create(directory.join("flight.csv"))?);
        writeln!(
            trace,
            "elapsed_ms,frame_interval_ms,delta_ms,leg,direction,speed,space,guard,room_ready_before,room_ready,\
             before_x,before_y,before_z,before_qx,before_qy,before_qz,before_qw,\
             proposed_x,proposed_y,proposed_z,proposed_qx,proposed_qy,proposed_qz,proposed_qw,\
             actual_x,actual_y,actual_z,actual_qx,actual_qy,actual_qz,actual_qw,\
             proposed_required,proposed_confirmed,required,confirmed,coarse,fine,reserved_bytes,gpu_budget,terrain_update_ms,turn_ready_before,placement_ready_before"
        )?;
        let turn_coverage = if matches!(
            std::env::var("MUNDUS_FLIGHT_TURN_COVERAGE").as_deref(),
            Ok("1")
        ) {
            let mut file =
                BufWriter::new(File::create(directory.join("flight_turn_coverage.csv"))?);
            writeln!(
                file,
                "flight_row,blocker,main_color,mirror_color,directional_shadow,local_shadow,absent_pages,stale_pages,preparing_pages"
            )?;
            Some(file)
        } else {
            None
        };
        let mut events = BufWriter::new(File::create(directory.join("flight_events.csv"))?);
        writeln!(events, "elapsed_ms,event,leg,direction,x,y,z,width,height")?;
        info!(
            "terrain flight world={} space={} samples={:?} origin={:?} spacing={} x={}..{} y={} z={} laps={} speed={speed}",
            index.id,
            space.id,
            layout.dimensions,
            layout.origin,
            layout.spacing,
            path.west.x,
            path.east,
            path.west.y,
            path.west.z,
            laps.unwrap_or(DEFAULT_LAPS),
        );
        Ok(Self {
            path,
            camera,
            first_turn_only: false,
            settled_startup_capture: false,
            capture_checkpoints: coverage_control || receiver_fixture.is_some(),
            coverage_control,
            directory: directory.to_owned(),
            trace,
            #[cfg(not(target_arch = "wasm32"))]
            focus: focus::Trace::new(directory)?,
            turn_coverage,
            events,
            standing_events,
            sun_motion: None,
            standing_hold,
            standing_depth_after,
            receiver_fixture,
            space: space.id.clone(),
            phase: Phase::Startup,
            end: None,
            #[cfg(not(target_arch = "wasm32"))]
            last_observation: None,
            legs: u32::from(laps.unwrap_or(DEFAULT_LAPS).get()) * 2,
            speed,
            started,
            last_frame: None,
            recorded_rows: 0,
            first_return_row: None,
            last_progress: Instant::now(),
            startup_ready: None,
            startup_capture_frames: 0,
            capture_pending: false,
            screenshot_save: None,
            sample: None,
            failure: None,
            target_image: None,
            coarse_save: None,
        })
    }

    pub(crate) fn material_witness(&self) -> Option<&crate::startup_coverage::MaterialWitness> {
        self.receiver_fixture.as_ref()?.material_witness.as_ref()
    }

    pub(crate) fn startup_coverage_path(&self) -> PathBuf {
        self.directory.join("startup_coverage.json")
    }

    /// Sample inside the verified fixed hold on an existing C3 workload-ledger row.
    pub(crate) fn valley_depth_row(&self) -> Option<u64> {
        let Phase::Standing(hold) = self.phase else {
            return None;
        };
        let elapsed = self.last_frame?.checked_duration_since(hold.start?)?;
        (self.camera.profile == FlightProfile::ValleyStill
            && hold.number == 1
            && (self.standing_depth_after..self.standing_hold).contains(&elapsed)
            && self.recorded_rows.is_multiple_of(8))
        .then_some(self.recorded_rows)
    }

    pub(crate) fn recorded_rows(&self) -> u64 {
        self.recorded_rows
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn pressure_progress(&self) -> FlightProgress {
        FlightProgress {
            observation: self.last_observation,
            end: self.end,
        }
    }

    pub(crate) fn first_return_row(&self) -> Option<u64> {
        self.first_return_row
    }

    pub(crate) fn recorded_at(&self) -> Option<Instant> {
        self.last_frame
    }

    pub(crate) fn elapsed_ms(&self) -> f64 {
        ms(self.started.elapsed())
    }

    pub(crate) fn camera(&self) -> Pose {
        pose(self.camera.profile.hold(1).map_or_else(
            || self.path.eye(self.path.west.x, Leg(1), self.camera),
            |hold| self.standing_camera(hold.direction),
        ))
    }

    pub(crate) fn receiver_fixture(&self) -> Option<&ReceiverFixture> {
        self.receiver_fixture.as_ref()
    }

    fn standing_camera(&self, direction: Leg) -> Transform {
        self.receiver_fixture.as_ref().map_or_else(
            || self.path.eye(self.path.east, direction, self.camera),
            ReceiverFixture::camera,
        )
    }

    fn event(
        &mut self,
        event: &str,
        elapsed: Duration,
        leg: Option<Leg>,
        at: Vec3,
        size: UVec2,
    ) -> io::Result<()> {
        let [x, y, z] = at.to_array();
        let (number, direction) = leg_fields(leg);
        let elapsed_ms = ms(elapsed);
        writeln!(
            self.events,
            "{elapsed_ms:.3},{event},{number},{direction},{x},{y},{z},{},{}",
            size.x, size.y
        )?;
        self.events.flush()?;
        info!("terrain flight {event} at {elapsed_ms:.3} ms leg={number} {direction} eye={at}");
        Ok(())
    }

    fn request_capture(
        &mut self,
        commands: &mut Commands,
        at: Vec3,
        target: Option<&mut crate::startup_coverage::StartupCoverage>,
    ) -> io::Result<bool> {
        if self.capture_pending || self.screenshot_save.is_some() {
            return Ok(false);
        }
        let leg = self.phase.leg();
        let name = leg.map_or_else(
            || {
                if target.is_some() {
                    "startup-target.png"
                } else {
                    "startup.png"
                }
                .to_owned()
            },
            |leg| format!("leg-{:02}-{}.png", leg.0, leg.direction()),
        );
        let path = self.directory.join(name);
        self.capture_pending = true;
        let mut entity = crate::main_view::screenshot(commands);
        let ticket = if let Some(probe) = target {
            let ticket = probe.request_target(
                entity.id(),
                ms(self.started.elapsed()),
                self.recorded_rows,
            )?;
            let marker = ticket.clone();
            entity.observe(
                move |_: On<Add<Capturing>>, frame: Res<bevy::diagnostic::FrameCount>| {
                    marker.extracted(frame.0)
                },
            );
            Some(ticket)
        } else {
            None
        };
        entity.observe(
            move |mut capture: On<ScreenshotCaptured>, mut route: ResMut<TerrainFlightRoute>, mut coverage: Option<ResMut<crate::startup_coverage::StartupCoverage>>| {
                route.capture_pending = false;
                let entity=capture.event().entity;
                let result = route.capture(&mut capture.event_mut().image, &path, leg, at, ticket.clone().map(|t|(t,entity)), coverage.as_deref_mut());
                if let Err(error) = result {
                    route.failure = Some(format!("{}: {error}", path.display()));
                }
            },
        );
        Ok(true)
    }

    fn capture(
        &mut self,
        image: &mut Image,
        path: &Path,
        leg: Option<Leg>,
        at: Vec3,
        target: Option<(Arc<crate::startup_coverage::ShotTicket>, Entity)>,
        coverage: Option<&mut crate::startup_coverage::StartupCoverage>,
    ) -> Result<(), Box<dyn Error>> {
        let elapsed = self.started.elapsed();
        let coverage = coverage.filter(|probe| probe.is_diagnostic());
        // The capture can arrive before a prepared draw reaches the final output.
        if !capture_pixel_variation(image)? {
            if target.is_some()
                && let Some(probe) = coverage
            {
                probe.invalidated()?;
            }
            return Ok(());
        }
        let size = image.size();
        let image = std::mem::take(image);
        if let Some((ticket, entity)) = target {
            // The next Update rechecks current demands after streaming before accepting the pixels.
            self.target_image = Some((ticket, entity, image, elapsed));
            return Ok(());
        }
        self.save_image(image, path);
        self.event("readback", elapsed, leg, at, size)?;
        self.last_progress = Instant::now();
        if let Some(leg) = leg {
            self.phase = Phase::Flying {
                leg,
                captured: true,
            };
        } else if let Some(coverage) = coverage {
            self.coarse_save = self.screenshot_save.take();
            coverage.coarse_readback(ms(elapsed))?;
        } else {
            self.start_after_capture(at)?;
        }
        Ok(())
    }

    fn save_image(&mut self, image: Image, path: &Path) {
        let path = path.to_owned();
        self.screenshot_save = Some(AsyncComputeTaskPool::get().spawn(async move {
            image
                .try_into_dynamic()
                .map_err(|error| error.to_string())
                .and_then(|image| {
                    image
                        .into_rgb8()
                        .save(&path)
                        .map_err(|error| error.to_string())
                })
                .map_err(|error| format!("{}: {error}", path.display()))
        }));
    }

    fn start_after_capture(&mut self, at: Vec3) -> io::Result<()> {
        if self.camera.profile.is_standing() {
            self.phase = Phase::FinishingStartupCapture;
            Ok(())
        } else {
            self.start_leg(Leg(1), at)
        }
    }

    fn start_leg(&mut self, leg: Leg, at: Vec3) -> io::Result<()> {
        self.phase = Phase::Flying {
            leg,
            captured: !self.capture_checkpoints,
        };
        self.event(
            "leg_started",
            self.started.elapsed(),
            Some(leg),
            at,
            UVec2::ZERO,
        )
    }

    fn flush(
        &mut self,
        terrain: &mut TerrainStream,
        meshes: &mut crate::geometry::MeshStream,
        textures: &mut crate::texture::TextureStream,
    ) -> io::Result<()> {
        self.trace.flush()?;
        #[cfg(not(target_arch = "wasm32"))]
        self.focus.flush()?;
        if let Some(file) = &mut self.turn_coverage {
            file.flush()?;
        }
        self.events.flush()?;
        self.flush_sun()?;
        terrain.flush()?;
        meshes.flush()?;
        textures.flush()
    }

    fn record_frame(
        &mut self,
        sample: &MotionSample,
        actual: Pose,
        room_ready: bool,
        terrain: &TerrainStream,
    ) -> Result<(Coverage, &'static str), Box<dyn Error>> {
        let now = Instant::now();
        let interval = self
            .last_frame
            .replace(now)
            .map_or(0., |last| ms(now - last));
        let elapsed = ms(now - self.started);
        let delta = ms(sample.delta);
        let speed = sample.speed;
        let (leg, direction) = match self.phase {
            Phase::Standing(hold) => (hold.number, hold.direction.direction()),
            _ => leg_fields(self.phase.leg()),
        };
        let outcome = sample.outcome(self.phase, actual);
        let coverage = Coverage::at(terrain, &self.space, Vec3::from_array(actual.translation));
        let (coarse, fine) = terrain.counts(&self.space);
        let (reserved, budget) = terrain.reservation();
        write!(
            self.trace,
            "{elapsed:.3},{interval:.3},{delta:.3},{leg},{direction},{speed},{},{outcome},{},{room_ready}",
            self.space, sample.room_ready,
        )?;
        for pose in [sample.before, sample.proposed, actual] {
            let [x, y, z] = pose.translation;
            let [qx, qy, qz, qw] = pose.rotation;
            write!(self.trace, ",{x},{y},{z},{qx},{qy},{qz},{qw}")?;
        }
        writeln!(
            self.trace,
            ",{},{},{},{},{coarse},{fine},{reserved},{budget},{:.6},{},{}",
            sample.coverage.required,
            sample.coverage.confirmed,
            coverage.required,
            coverage.confirmed,
            ms(terrain.update_duration()),
            readiness_field(sample.turn_ready),
            readiness_field(sample.placement_ready),
        )?;
        self.recorded_rows += 1;
        if sample.turn_coverage.is_some() {
            self.record_turn_coverage(sample)?;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let segment = match self.phase {
                Phase::Startup | Phase::FinishingStartupCapture => FlightSegment::Startup,
                Phase::Flying { leg, .. } => FlightSegment::Flight {
                    lap: leg.0.div_ceil(2),
                    leg: leg.0,
                },
                Phase::Standing(hold) => FlightSegment::Standing { hold: hold.number },
            };
            self.last_observation = Some(FlightObservation {
                row: self.recorded_rows,
                elapsed_ms: elapsed,
                segment,
                direction,
                motion: outcome,
                distance_meters: Vec3::from_array(sample.before.translation)
                    .distance(Vec3::from_array(actual.translation)),
            });
        }
        Ok((coverage, outcome))
    }

    fn record_turn_coverage(&mut self, sample: &MotionSample) -> io::Result<()> {
        let (Some(file), Some(coverage)) = (&mut self.turn_coverage, &sample.turn_coverage) else {
            return Ok(());
        };
        let row = self.recorded_rows;
        let blocker = match coverage {
            Ok(pages) if !pages.is_empty() => {
                // Each row counts one exact combination of coverage criteria.
                // A page can match none when the volume requires the entire space.
                for (source, counts) in pages {
                    writeln!(
                        file,
                        "{row},pages,{},{},{},{},{},{},{}",
                        source.main_color,
                        source.mirror_color,
                        source.directional_shadow,
                        source.local_shadow,
                        counts.absent,
                        counts.stale,
                        counts.preparing,
                    )?;
                }
                return Ok(());
            }
            Ok(_) => "unattributed",
            Err(PlacementCoverageBlocker::RoomRevision) => "room_revision",
            Err(PlacementCoverageBlocker::NoDemand) => "no_demand",
            Err(PlacementCoverageBlocker::PendingEdits) => "pending_edits",
        };
        writeln!(file, "{row},{blocker},,,,,,,")
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "The route observes streaming readiness and uses the combined run's startup timeout"
    )]
    fn update(
        &mut self,
        commands: &mut Commands,
        camera: Transform,
        room_ready: bool,
        terrain: &TerrainStream,
        capture_assets_ready: bool,
        mut probe: Option<&mut crate::startup_coverage::StartupCoverage>,
        startup_timeout: Duration,
    ) -> Result<bool, Box<dyn Error>> {
        let sample = self.sample.take().ok_or("missing flight motion sample")?;
        // Ordinary Game holds the route until the initial render is acknowledged.
        if self.recorded_rows == 0 {
            self.last_progress = Instant::now();
        }
        let actual = pose(camera);
        let (coverage, outcome) = self.record_frame(&sample, actual, room_ready, terrain)?;
        if self.first_return_row.is_none()
            && matches!(self.phase.leg(), Some(Leg(2)))
            && outcome == "accepted"
            && actual.translation[0] < sample.before.translation[0]
        {
            self.first_return_row = Some(self.recorded_rows);
        }
        if let Some(task) = &mut self.screenshot_save
            && let Some(result) = block_on(poll_once(task))
        {
            self.screenshot_save = None;
            result?;
        }
        if let Some(task) = &mut self.coarse_save
            && let Some(result) = block_on(poll_once(task))
        {
            self.coarse_save = None;
            result?;
        }
        if let Some(error) = self.failure.take() {
            return Err(error.into());
        }
        let watchdog = if matches!(self.phase, Phase::Startup) {
            startup_timeout
        } else {
            STALL_TIMEOUT
        };
        if self.last_progress.elapsed() > watchdog {
            if matches!(self.phase, Phase::Startup)
                && let Some(probe) = probe.as_deref_mut()
            {
                probe.timeout()?;
            }
            return Err(format!(
                "terrain flight stalled for {watchdog:?} at {}",
                camera.translation
            )
            .into());
        }
        if probe.as_ref().is_some_and(|probe| probe.witness_captured()) {
            return Ok(self.screenshot_save.is_none());
        }
        let x = camera.translation.x;
        if matches!(self.phase, Phase::Startup)
            && let Some(probe) = probe.as_deref_mut()
        {
            if actual != self.camera() {
                return Err("startup coverage camera moved before target readback".into());
            }
            let now = self.started.elapsed();
            let scoped = probe.is_material_witness();
            let capture_gate = coverage.ready() && (scoped || room_ready);
            if capture_gate && probe.first_target_ready(ms(now))? {
                self.event("target_ready", now, None, camera.translation, UVec2::ZERO)?;
            }
            if let Some((ticket, entity, image, elapsed)) = self.target_image.take() {
                if capture_gate
                    && let Some(receipt) =
                        ticket.accepted(entity, probe.target_generation(), image.size())
                {
                    let size = image.size();
                    self.save_image(image, &self.directory.join("startup-target.png"));
                    probe.target_readback(ms(elapsed), receipt.clone())?;
                    self.event("target_readback", elapsed, None, camera.translation, size)?;
                    if scoped {
                        self.last_progress = Instant::now();
                    } else {
                        self.start_after_capture(camera.translation)?;
                    }
                    return Ok(false);
                }
                probe.invalidated()?;
            }
            if scoped || probe.coarse_captured() {
                if capture_gate
                    && !self.capture_pending
                    && self.screenshot_save.is_none()
                    && probe.target_generation().is_some()
                {
                    self.request_capture(commands, camera.translation, Some(probe))?;
                }
                return Ok(false);
            }
        }
        match self.phase {
            Phase::Startup if !self.capture_checkpoints => {
                self.last_progress = Instant::now();
                if let Some(hold) = self.camera.profile.hold(1) {
                    self.phase = Phase::Standing(hold);
                } else {
                    self.start_leg(Leg(1), camera.translation)?;
                }
            }
            Phase::Startup => {
                let motion_ready = room_ready && coverage.ready();
                let capture_ready = !self.settled_startup_capture
                    || crate::spawn_capture::settled_for_capture(
                        &mut self.startup_capture_frames,
                        motion_ready
                            && capture_assets_ready
                            && terrain.spawn_capture_ready(&self.space, camera.translation),
                    );
                if !motion_ready {
                    return Ok(false);
                }
                let now = self.started.elapsed();
                let startup_ready = if let Some(ready) = self.startup_ready {
                    ready
                } else {
                    self.startup_ready = Some(now);
                    if let Some(probe) = probe {
                        probe.coarse_ready(ms(now))?;
                    }
                    self.event("startup_ready", now, None, camera.translation, UVec2::ZERO)?;
                    now
                };
                if !capture_ready {
                    return Ok(false);
                }
                if self.request_capture(commands, camera.translation, None)?
                    && self.settled_startup_capture
                {
                    info!(
                        elapsed_ms = ms(now),
                        capture_wait_ms = ms(now.saturating_sub(startup_ready)),
                        "terrain flight startup capture requested"
                    );
                }
            }
            Phase::FinishingStartupCapture => {
                if self.screenshot_save.is_none()
                    && self.coarse_save.is_none()
                    && room_ready
                    && coverage.ready()
                    && let Some(hold) = self.camera.profile.hold(1)
                {
                    self.phase = Phase::Standing(hold);
                }
            }
            Phase::Standing(mut hold) => {
                let expected = pose(self.standing_camera(hold.direction));
                hold.observe_pose(expected, &sample, actual)?;
                let observed = self.last_frame.expect("recorded this flight row");
                self.last_progress = observed;
                let duration = self
                    .camera
                    .hold_duration(hold.direction, self.standing_hold);
                if let Some(event) = hold.boundary(observed, duration) {
                    let cut = sample.before.rotation != actual.rotation;
                    let events = self.standing_events.as_mut().expect("standing route");
                    writeln!(
                        events,
                        "{},{:.3},{event},{},{},{cut}",
                        self.recorded_rows,
                        ms(observed - self.started),
                        hold.number,
                        hold.direction.direction()
                    )?;
                    events.flush()?;
                    if event == "hold_finished" {
                        if let Some(next) = self.camera.profile.hold(hold.number + 1) {
                            self.phase = Phase::Standing(next);
                            return Ok(false);
                        }
                        self.event(
                            "completed",
                            observed - self.started,
                            None,
                            camera.translation,
                            UVec2::ZERO,
                        )?;
                        return Ok(true);
                    }
                }
                self.phase = Phase::Standing(hold);
            }
            Phase::Flying { leg, captured } => {
                if self.coverage_control && !coverage.ready() {
                    return Err("terrain coverage control lost its confirmed core".into());
                }
                match outcome {
                    "accepted" => self.last_progress = Instant::now(),
                    "held" if self.coverage_control && !sample.coverage.ready() => {}
                    "stationary" => {}
                    _ => {
                        return Err(
                            format!("flight did not apply the requested pose ({outcome})").into(),
                        );
                    }
                }
                if !captured && x == self.path.midpoint() {
                    self.request_capture(commands, camera.translation, None)?;
                }
                // Keep the entire ordinary startup, outbound flight and turn. Leave a
                // spatial tail so GPU queries retire and the 1 Hz OS foreground
                // sampler can bracket the first returning 128 m at 187.5 m/s.
                let return_tail = 384_f32.min((self.path.east - self.path.west.x) * 0.25);
                if self.first_turn_only
                    && leg.0 == 2
                    && outcome == "accepted"
                    && self.path.east - x >= return_tail
                {
                    self.event(
                        "first_turn_completed",
                        self.started.elapsed(),
                        Some(leg),
                        camera.translation,
                        UVec2::ZERO,
                    )?;
                    return Ok(true);
                }
                if captured && x == self.path.endpoint(leg) {
                    if leg.0 == self.legs
                        && (self.screenshot_save.is_some() || self.coarse_save.is_some())
                    {
                        return Ok(false);
                    }
                    let elapsed = self.started.elapsed();
                    self.event(
                        "leg_finished",
                        elapsed,
                        Some(leg),
                        camera.translation,
                        UVec2::ZERO,
                    )?;
                    if leg.0 == self.legs {
                        self.event(
                            "completed",
                            elapsed,
                            Some(leg),
                            camera.translation,
                            UVec2::ZERO,
                        )?;
                        return Ok(true);
                    }
                    self.start_leg(Leg(leg.0 + 1), camera.translation)?;
                }
            }
        }
        Ok(false)
    }
}

fn capture_pixel_variation(image: &Image) -> Result<bool, Box<dyn Error>> {
    let format = image.texture_descriptor.format;
    if !matches!(
        format,
        TextureFormat::Rgba8Unorm
            | TextureFormat::Rgba8UnormSrgb
            | TextureFormat::Bgra8Unorm
            | TextureFormat::Bgra8UnormSrgb
    ) {
        return Err(format!("unsupported flight readback format: {format:?}").into());
    }
    let bytes = image
        .data
        .as_deref()
        .ok_or("flight readback had no pixels")?;
    let Some((first, rest)) = bytes.as_chunks::<4>().0.split_first() else {
        return Ok(false);
    };
    Ok(rest.iter().any(|pixel| pixel[..3] != first[..3]))
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.
}

fn leg_fields(leg: Option<Leg>) -> (u32, &'static str) {
    leg.map_or((0, ""), |leg| (leg.0, leg.direction()))
}

fn readiness_field(ready: Option<bool>) -> &'static str {
    ready.map_or("", |ready| if ready { "true" } else { "false" })
}

pub(crate) fn drive(
    mut route: ResMut<TerrainFlightRoute>,
    time: Res<Time<Real>>,
    pilot: Res<Pilot>,
    mut motion: ResMut<Motion>,
) {
    if route.end.is_some() {
        return;
    }
    if route.camera.profile == FlightProfile::StartupTurn
        && matches!(route.phase, Phase::Startup)
        && let Some(hold) = route.camera.profile.hold(2)
    {
        route.phase = Phase::Standing(hold);
        route.last_progress = Instant::now();
    }
    let before = pilot.pose;
    let (eye, speed) = match route.phase {
        Phase::Startup | Phase::FinishingStartupCapture => (crate::transform(before), 0.0),
        Phase::Standing(hold) => (route.standing_camera(hold.direction), 0.0),
        Phase::Flying { leg, captured } => {
            let speed = leg.speed(route.speed);
            let distance = time.delta_secs() * speed;
            let distance = if route.coverage_control {
                distance.min(route.path.max_step)
            } else {
                distance
            };
            let eye = route
                .path
                .step(before.translation[0], leg, captured, distance, route.camera);
            (eye, speed)
        }
    };
    let proposed = pose(eye);
    if proposed != before {
        motion.0 = Some(eye);
    }
    route.sample = Some(MotionSample {
        before,
        proposed,
        coverage: Coverage::default(),
        room_ready: false,
        turn_ready: None,
        turn_coverage: None,
        placement_ready: None,
        delta: time.delta(),
        speed,
    });
}

pub(crate) fn observe_startup_turn(
    route: Res<TerrainFlightRoute>,
    pilot: Res<Pilot>,
    frame: Res<FrameCount>,
) {
    if let Phase::Standing(StandingHold { start: None, .. }) = route.phase
        && let Some(sample) = &route.sample
        && sample.before.rotation != pilot.pose.rotation
        && sample.proposed == pilot.pose
    {
        eprintln!(
            "mundus_startup event=first_turn_applied elapsed_us={} app_frame={} flight_row={} eye={:?} from_rotation={:?} to_rotation={:?}",
            route.started.elapsed().as_micros(),
            frame.0,
            route.recorded_rows + 1,
            pilot.pose.translation,
            sample.before.rotation,
            pilot.pose.rotation,
        );
    }
}

pub(crate) fn sample_guard(
    mut route: ResMut<TerrainFlightRoute>,
    pilot: Res<Pilot>,
    stream: Res<Stream>,
    terrain: Res<TerrainStream>,
) {
    let trace_turn_coverage = route.turn_coverage.is_some();
    let Some(sample) = route.sample.as_mut() else {
        return;
    };
    sample.coverage = Coverage::at(&terrain, &pilot.space, sample.proposed.translation.into());
    sample.room_ready = stream.motion_ready(&pilot.space);
    if !trace_turn_coverage {
        return;
    }
    let turn = Pose {
        rotation: sample.proposed.rotation,
        ..sample.before
    };
    let turn_ready = sample.before.rotation == sample.proposed.rotation
        || stream.placements_cover_motion_pose(&pilot.space, turn);
    sample.turn_ready = Some(turn_ready);
    sample.placement_ready = Some(if turn == sample.proposed && turn != sample.before {
        turn_ready
    } else {
        stream.placements_cover_motion_pose(&pilot.space, sample.proposed)
    });
    if !turn_ready {
        sample.turn_coverage = Some(stream.missing_placement_coverage(&pilot.space, turn));
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "The flight periodically reads the actual camera and flushes its streaming evidence"
)]
pub(crate) fn record(
    mut commands: Commands,
    mut route: ResMut<TerrainFlightRoute>,
    pilot: Res<Pilot>,
    camera: Single<&Transform, With<MainEye>>,
    stream: Res<Stream>,
    suns: Query<&Transform, With<DirectionalLight>>,
    mut terrain: ResMut<TerrainStream>,
    mut meshes: ResMut<crate::geometry::MeshStream>,
    mut textures: ResMut<crate::texture::TextureStream>,
    mut exit: MessageWriter<AppExit>,
    mut probe: Option<ResMut<crate::startup_coverage::StartupCoverage>>,
    #[cfg(not(target_arch = "wasm32"))] pressure: Option<Res<crate::memory::PressureRoute>>,
    #[cfg(not(target_arch = "wasm32"))] window: focus::WindowState,
) {
    if route.end.is_some() {
        return;
    }
    #[cfg(not(target_arch = "wasm32"))]
    let startup_timeout = pressure
        .as_deref()
        .map_or(STALL_TIMEOUT, crate::memory::PressureRoute::ready_timeout);
    #[cfg(target_arch = "wasm32")]
    let startup_timeout = STALL_TIMEOUT;
    let result = if route.space == pilot.space {
        let room_ready = if matches!(route.phase, Phase::Flying { .. }) {
            stream.motion_ready(&pilot.space)
        } else {
            stream.ready(&pilot.space)
        };
        let sample_sun = route.sun_motion.is_some()
            && matches!(route.phase, Phase::Flying { .. } | Phase::Standing(_));
        let capture_assets_ready =
            route.settled_startup_capture && meshes.settled() && textures.settled();
        let previous_row = route.recorded_rows;
        route
            .update(
                &mut commands,
                **camera,
                room_ready,
                &terrain,
                capture_assets_ready,
                probe.as_deref_mut().filter(|probe| probe.is_diagnostic()),
                startup_timeout,
            )
            .and_then(|complete| {
                if sample_sun && route.recorded_rows != previous_row {
                    let sun = stream
                        .room_sun(&pilot.space)
                        .and_then(|light| suns.get(light).ok());
                    route.record_sun(&stream, sun)?;
                }
                Ok(complete)
            })
    } else {
        Err("terrain flight unexpectedly changed space".into())
    };
    #[cfg(not(target_arch = "wasm32"))]
    let result = result.and_then(|complete| {
        let elapsed = route.elapsed_ms();
        let row = route.recorded_rows;
        route.focus.record(&window, elapsed, row)?;
        Ok(complete)
    });
    if matches!(result, Ok(false)) {
        return;
    }
    let flushed = route.flush(&mut terrain, &mut meshes, &mut textures);
    match result.and_then(|_| Ok(flushed?)) {
        Ok(()) => {
            route.end = Some(FlightEnd::Complete);
            #[cfg(not(target_arch = "wasm32"))]
            if pressure.is_some() {
                return;
            }
            exit.write(AppExit::Success);
        }
        Err(error) => {
            route.end = Some(FlightEnd::Failed);
            error!("terrain flight: {error}");
            exit.write(AppExit::error());
        }
    }
}

#[cfg(test)]
mod tests {
    use mundus_world::{Bounds, SpawnPoint, WorldIndex};

    use super::*;

    #[test]
    fn unprepared_placement_coverage_can_apply_the_full_pose() {
        let before = Pose::IDENTITY;
        let proposed = Pose {
            translation: [6.0, 0.0, 0.0],
            rotation: Quat::from_rotation_y(1.0).to_array(),
        };
        let sample = MotionSample {
            before,
            proposed,
            coverage: Coverage {
                required: 9,
                confirmed: 9,
            },
            room_ready: true,
            turn_ready: Some(false),
            turn_coverage: None,
            placement_ready: Some(false),
            delta: Duration::from_millis(16),
            speed: 150.0,
        };
        let phase = Phase::Flying {
            leg: Leg(2),
            captured: false,
        };
        assert_eq!(sample.outcome(phase, before), "unexpected");
        assert_eq!(
            sample.outcome(
                phase,
                Pose {
                    rotation: proposed.rotation,
                    ..before
                },
            ),
            "held",
        );
        assert_eq!(sample.outcome(phase, proposed), "accepted");
    }

    #[test]
    fn standing_turn_is_observed_before_placement_coverage() {
        let before = Pose::IDENTITY;
        let proposed = Pose {
            rotation: Quat::from_rotation_y(1.0).to_array(),
            ..before
        };
        let sample = MotionSample {
            before,
            proposed,
            coverage: Coverage {
                required: 9,
                confirmed: 9,
            },
            room_ready: true,
            turn_ready: Some(false),
            turn_coverage: None,
            placement_ready: Some(false),
            delta: Duration::from_millis(16),
            speed: 0.,
        };
        let mut hold = FlightProfile::SnapTurn.hold(2).unwrap();
        let phase = Phase::Standing(hold);
        assert_eq!(sample.outcome(phase, before), "unexpected");
        assert!(hold.observe_pose(proposed, &sample, before).is_err());
        assert_eq!(hold.observe_pose(proposed, &sample, proposed), Ok(()));
        assert_eq!(
            hold.boundary(Instant::now(), STANDING_HOLD),
            Some("hold_started")
        );
        assert!(hold.observe_pose(proposed, &sample, before).is_err());
    }

    fn corpus() -> (Space, TerrainLayout) {
        let space = Space {
            id: "terrain-corpus".into(),
            scene: "world/terrain-corpus.json".into(),
            bounds: Bounds {
                min: [0., -32., 0.],
                max: [512., 32., 512.],
            },
        };
        let layout = TerrainLayout {
            origin: [0.; 2],
            spacing: 0.5,
            dimensions: [1025; 2],
        };
        (space, layout)
    }

    #[test]
    fn coastal_material_fixture_selects_one_opaque_witness_page() {
        let mut space = corpus().0;
        space.id = "coastal-highlands".into();
        space.bounds = Bounds {
            min: [-30000.0, -240.0, -30000.0],
            max: [40240.0, 2080.0, 40240.0],
        };
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tools/fixtures/coastal-v8-material-witness.json");
        let fixture = ReceiverFixture::read(&fixture, &space).unwrap();
        let witness = fixture.material_witness.as_ref().unwrap();
        assert_eq!(witness.placement, "streaming-prop-000410");
        assert_eq!(
            witness.page,
            mundus_world::PlacementPageId {
                cell: [7, 22],
                shard: 0
            }
        );
        assert_eq!(fixture.camera().translation.to_array(), fixture.eye);
    }

    #[test]
    fn extended_snap_west_hold_leaves_east_and_default_durations_intact() {
        let profile = FlightProfile::SnapTurn;
        let default_camera = profile.with_pitch(None);
        let extended_camera = profile
            .with_pitch(None)
            .with_west_hold(Some("16".parse().unwrap()));
        let now = Instant::now();
        for number in 1..=SNAP_HOLDS {
            let mut hold = profile.hold(number).unwrap();
            let default = default_camera.hold_duration(hold.direction, STANDING_HOLD);
            let duration = extended_camera.hold_duration(hold.direction, STANDING_HOLD);
            assert_eq!(default, Duration::from_secs(8));
            assert_eq!(
                duration,
                Duration::from_secs(if hold.direction.east() { 8 } else { 16 })
            );
            assert_eq!(hold.boundary(now, duration), Some("hold_started"));
            assert_eq!(
                hold.boundary(now + duration - Duration::from_millis(1), duration),
                None
            );
            assert_eq!(
                hold.boundary(now + duration, duration),
                Some("hold_finished")
            );
        }
    }

    #[test]
    fn standing_holds_use_the_same_endpoint_and_start_the_clock_on_the_observed_pose() {
        let (space, layout) = corpus();
        let observed = Instant::now();
        let mut directions = Vec::new();
        for profile in [
            FlightProfile::ValleyStill,
            FlightProfile::SeaStill,
            FlightProfile::SnapTurn,
            FlightProfile::StartupTurn,
        ] {
            let camera = profile
                .with_pitch(Some("-4".parse().unwrap()))
                .with_height(Some(12.), None);
            let path = FlightPath::new(&space, layout, camera).unwrap();
            let mut eyes = Vec::new();
            for number in 1.. {
                let Some(mut hold) = profile.hold(number) else {
                    break;
                };
                let eye = path.eye(path.east, hold.direction, camera);
                assert_eq!(eye.translation, Vec3::new(path.east, 12., path.west.z));
                let now = observed + Duration::from_secs(u64::from(number) * 13);
                assert_eq!(hold.boundary(now, STANDING_HOLD), Some("hold_started"));
                assert_eq!(
                    hold.boundary(
                        now + STANDING_HOLD - Duration::from_millis(1),
                        STANDING_HOLD
                    ),
                    None
                );
                assert_eq!(
                    hold.boundary(now + STANDING_HOLD, STANDING_HOLD),
                    Some("hold_finished")
                );
                eyes.push(eye);
            }
            directions.push(eyes);
        }
        let [valley, sea, snap, startup] = directions.as_slice() else {
            unreachable!()
        };
        assert_eq!((valley.len(), sea.len()), (1, 1));
        assert!(valley[0].forward().x < -0.99 && sea[0].forward().x > 0.99);
        assert_eq!(valley[0].forward().y, sea[0].forward().y);
        assert_eq!(*snap, [valley[0], sea[0]].repeat(SNAP_HOLDS as usize / 2));
        assert_eq!(*startup, [valley[0], sea[0]]);
    }

    #[test]
    fn flight_corpus_path_crosses_58_columns_away_from_the_edges() {
        let (space, layout) = corpus();
        let path = FlightPath::new(&space, layout, FlightProfile::default().with_pitch(None))
            .expect("valid corpus path");
        assert_eq!(path.west, Vec3::new(28., 14., 260.));
        assert_eq!(path.east, 484.);
        assert_eq!(path.midpoint(), 256.);
        assert_eq!(path.max_step, 3.6);
    }

    #[test]
    fn cropped_flight_stays_centered_inside_the_full_path() {
        let (space, layout) = corpus();
        let camera = FlightProfile::Sweep.with_pitch(None);
        let full = FlightPath::new(&space, layout, camera).unwrap();
        let read = |span| FlightPath::new(&space, layout, camera.with_span(Some(span)));
        for (span, west, east) in [(8., 252., 260.), (128., 192., 320.), (456., 28., 484.)] {
            let path = read(span).unwrap();
            assert_eq!(path.west, Vec3::new(west, full.west.y, full.west.z));
            assert_eq!(path.east, east);
            assert_eq!(path.midpoint(), full.midpoint());
            assert_eq!(path.max_step, full.max_step);
            assert_eq!(path.sweep_top, full.sweep_top);
            assert_eq!(
                path.step(west, Leg(1), false, path.max_step, camera)
                    .translation
                    .x,
                west + path.max_step,
            );
            assert_eq!(
                path.step(east, Leg(2), false, path.max_step, camera)
                    .translation
                    .x,
                east - path.max_step,
            );
            assert_eq!(path.endpoint(Leg(1)), east);
            assert_eq!(path.endpoint(Leg(2)), west);
        }
        for span in [-1., 0., 7.99, 456.001, f64::NAN, f64::INFINITY] {
            assert!(read(span).is_err());
        }
        let standing = FlightProfile::ValleyStill
            .with_pitch(None)
            .with_span(Some(128.));
        assert!(FlightPath::new(&space, layout, standing).is_err());
    }

    #[test]
    fn flight_steps_stop_at_the_configured_checkpoints() {
        let path = FlightPath {
            west: Vec3::ZERO,
            east: 80.,
            max_step: 3.6,
            sweep_top: 40.,
        };
        for camera in [
            FlightProfile::Straight.with_pitch(None),
            FlightProfile::Straight.with_pitch(Some("0".parse().unwrap())),
            FlightProfile::Sweep.with_pitch(None),
        ] {
            assert_eq!(path.step(0., Leg(1), false, 80., camera).translation.x, 40.);
            assert_eq!(path.step(0., Leg(1), true, 80., camera).translation.x, 80.);
            assert_eq!(
                path.step(39., Leg(1), false, 80., camera).translation.x,
                40.
            );
            assert_eq!(
                path.step(40., Leg(1), false, 80., camera).translation.x,
                40.
            );
            assert_eq!(path.step(79., Leg(1), true, 80., camera).translation.x, 80.);
            assert_eq!(
                path.step(41., Leg(2), false, 80., camera).translation.x,
                40.
            );
            assert_eq!(path.step(1., Leg(2), true, 80., camera).translation.x, 0.);
        }
    }

    #[test]
    fn flight_pitch_preserves_legacy_orientation_and_faces_the_horizon_in_both_legs() {
        let (space, layout) = corpus();
        let path =
            FlightPath::new(&space, layout, FlightProfile::default().with_pitch(None)).unwrap();
        for leg in [Leg(1), Leg(2)] {
            let legacy = Transform::from_translation(path.west)
                .looking_to(Vec3::new(leg.sign(), -1.6, 0.0), Vec3::Y);
            let default = path.eye(path.west.x, leg, FlightProfile::Straight.with_pitch(None));
            assert_eq!(default, legacy);
            let level = path.eye(
                path.west.x,
                leg,
                FlightProfile::Straight.with_pitch(Some("0".parse().unwrap())),
            );
            assert_eq!(level.translation, legacy.translation);
            assert_eq!(level.forward().y, 0.0);
            assert!((level.forward().x - leg.sign()).abs() < 1e-6);
            for degrees in [-40.0_f32, 30.0] {
                let configured = path.eye(
                    path.west.x,
                    leg,
                    FlightProfile::Straight.with_pitch(Some(degrees.to_string().parse().unwrap())),
                );
                let forward = configured.forward();
                assert!((forward.y.asin().to_degrees() - degrees).abs() < 1e-4);
                assert_eq!(forward.x.signum(), leg.sign());
            }
        }
    }

    #[test]
    fn sweep_camera_is_repeatable_bounded_and_looks_to_both_sides() {
        let (space, layout) = corpus();
        let path =
            FlightPath::new(&space, layout, FlightProfile::default().with_pitch(None)).unwrap();
        let camera = FlightProfile::Sweep.with_pitch(Some("0".parse().unwrap()));
        let at = |fraction: f32, leg| {
            let x = path.west.x + fraction * (path.east - path.west.x);
            path.eye(x, leg, camera)
        };

        for leg in [Leg(1), Leg(2)] {
            for step in 0..=128 {
                let fraction = step as f32 / 128.;
                let eye = at(fraction, leg);
                let forward = eye.forward();
                assert_eq!(eye, at(fraction, Leg(leg.0 + 2)));
                assert_eq!(eye.translation.z, path.west.z);
                assert!((path.west.y..=space.bounds.max[1]).contains(&eye.translation.y));
                assert_eq!(forward.x.signum(), leg.sign());
                assert!(forward.y.abs() <= 8.01_f32.to_radians().sin());
            }
            for (fraction, x) in [(0., path.west.x), (1., path.east)] {
                let eye = at(fraction, leg);
                assert_eq!(eye.translation, Vec3::new(x, path.west.y, path.west.z));
                assert!(eye.forward().distance(Vec3::X * leg.sign()) < 1e-6);
            }
            assert!(at(0.5, leg).forward().z > 0.8);
            assert!(at(1. / 6., leg).forward().z < -0.8);
            assert!(at(5. / 6., leg).forward().z < -0.8);
            assert!(at(0.125, leg).forward().y > 0.13);
            assert!(at(0.375, leg).forward().y < -0.13);
            assert_eq!(at(0.5, leg).translation.y, space.bounds.max[1]);
        }

        let mut tall_space = space;
        tall_space.bounds.max[1] = 256.;
        let tall_path = FlightPath::new(&tall_space, layout, camera).unwrap();
        let top = tall_path
            .eye(tall_path.midpoint(), Leg(1), camera)
            .translation
            .y;
        assert_eq!(top - tall_path.west.y, 40.);
    }

    #[test]
    fn flight_height_overrides_stay_inside_authored_bounds() {
        let (space, layout) = corpus();
        let sweep = FlightProfile::Sweep.with_pitch(None);
        let new = |altitude, sweep_rise| {
            FlightPath::new(&space, layout, sweep.with_height(altitude, sweep_rise))
        };
        let path = new(Some(-12.), Some(30.)).unwrap();
        let view = sweep.with_height(Some(-12.), Some(30.));
        assert_eq!(path.eye(path.west.x, Leg(1), view).translation.y, -12.);
        assert_eq!(path.eye(path.midpoint(), Leg(1), view).translation.y, 18.);
        assert_eq!(path.eye(path.east, Leg(2), view).translation.y, -12.);
        assert!(new(Some(-33.), None).is_err());
        assert!(new(Some(33.), None).is_err());
        assert!(new(Some(12.), Some(21.)).is_err());
        assert!(new(Some(12.), Some(f32::INFINITY)).is_err());
        assert_eq!(new(Some(12.), None).unwrap().sweep_top, 32.);
    }

    #[test]
    fn flight_setup_records_resolved_pitch_and_layout_time() {
        let (space, layout) = corpus();
        let temp = tempfile::tempdir().unwrap();
        let scene_path = temp.path().join(&space.scene);
        fs::create_dir_all(scene_path.parent().unwrap()).unwrap();
        let scene = SpaceScene {
            version: mundus_world::WORLD_FORMAT_VERSION,
            space: space.id.clone(),
            placements: Vec::new(),
            terrain: None,
            terrain_pages: Some(layout),
            sun: None,
            water_surfaces: Vec::new(),
            grass_patches: Vec::new(),
        };
        fs::write(scene_path, serde_json::to_vec(&scene).unwrap()).unwrap();
        let vfs = Vfs::new(vec![mundus_vfs::Mount::loose(temp.path()).unwrap()]);
        let index = WorldIndex {
            version: mundus_world::WORLD_INDEX_FORMAT_VERSION,
            record_bases: Vec::new(),
            representation: WorldRepresentation::Cooked,
            id: space.id.clone(),
            spawn: SpawnPoint {
                space: space.id.clone(),
                pose: Pose::IDENTITY,
            },
            spaces: vec![space],
            portals: Vec::new(),
            textures: Vec::new(),
            meshes: Vec::new(),
        };
        let index = crate::test_content::world(&vfs, std::sync::Arc::new(index));
        for (subdir, camera, expected_pitch, profile, height, rise) in [
            (
                "level",
                FlightProfile::Straight.with_pitch(Some("0".parse().unwrap())),
                0.0,
                None,
                None,
                None,
            ),
            (
                "legacy",
                FlightProfile::default().with_pitch(None),
                f64::from(-1.6_f32).atan().to_degrees(),
                None,
                None,
                None,
            ),
            (
                "sweep",
                FlightProfile::Sweep.with_pitch(None),
                -12.0,
                Some("sweep"),
                None,
                None,
            ),
            (
                "sweep-height",
                FlightProfile::Sweep
                    .with_pitch(None)
                    .with_height(Some(-12.), Some(30.))
                    .with_span(Some(112.)),
                -12.0,
                Some("sweep"),
                Some(-12.),
                Some(30.),
            ),
        ] {
            let output = temp.path().join(subdir);
            let route = TerrainFlightRoute::new(
                &output,
                &vfs,
                &index,
                None,
                None,
                camera,
                Instant::now(),
                false,
            )
            .unwrap();
            let setup: serde_json::Value =
                serde_json::from_slice(&fs::read(output.join("flight_setup.json")).unwrap())
                    .unwrap();
            assert_eq!(setup["pitch_degrees"].as_f64(), Some(expected_pitch));
            let (west, east, span) = if camera.span.is_some() {
                (200., 312., 112.)
            } else {
                (28., 484., 456.)
            };
            let altitude = height.unwrap_or(14.);
            assert_eq!(
                setup["west_endpoint"],
                serde_json::json!([west, altitude, 260.]),
            );
            assert_eq!(
                setup["east_endpoint"],
                serde_json::json!([east, altitude, 260.]),
            );
            assert_eq!(setup["span_meters"], serde_json::json!(span));
            assert_eq!(
                setup
                    .get("requested_span_meters")
                    .and_then(serde_json::Value::as_f64),
                camera.span,
            );
            assert_eq!(
                setup.get("profile").and_then(serde_json::Value::as_str),
                profile
            );
            assert!(setup["layout_prepare_ms"].as_f64().unwrap() >= 0.0);
            assert_eq!(
                setup
                    .get("altitude_meters")
                    .and_then(serde_json::Value::as_f64),
                height
            );
            assert_eq!(
                setup
                    .get("sweep_rise_meters")
                    .and_then(serde_json::Value::as_f64),
                rise
            );
            assert_eq!(
                route.camera().translation,
                [west as f32, altitude as f32, 260.]
            );
        }
    }
}
