use std::{
    any::TypeId,
    fs::{self, File},
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
    str::FromStr,
    time::{Duration, Instant},
};

use bevy::{
    app::AppExit,
    camera::visibility::VisibleEntities,
    ecs::system::SystemParam,
    prelude::*,
    render::view::screenshot::{Screenshot, ScreenshotCaptured},
    tasks::{AsyncComputeTaskPool, Task, block_on, poll_once},
};
use mundus_world::{NativeWorld, Pose, TerrainBrush, TerrainEdit, TerrainLod, TerrainTile};

use crate::{
    Pilot, SceneIndex,
    editor::Editor,
    geometry::{MeshStream, handle_text},
    portal::Motion,
    pose,
    render::MainEye,
    stream::Stream,
    terrain::{TerrainStream, edit::TerrainEditStatus},
    texture::TextureStream,
};

const SPACE: &str = "terrain-corpus";
const NEAR_SAMPLE: [u32; 2] = [512, 520];
const FAR_SAMPLE: [u32; 2] = [560, 592];
const SEAM: [[u32; 2]; 2] = [[31, 32], [32, 32]];
const FAR_LEAF: TerrainTile = TerrainTile {
    level: 1,
    coord: [17, 18],
};
const FAR_STITCH: u8 = TerrainTile::X_MAX;
const BRUSHES: [(TerrainBrush, [u32; 2], f32); 2] = [
    (
        TerrainBrush {
            center: [256., 260.],
            radius: 1.5,
            edit: TerrainEdit::Height { delta: 4. },
        },
        NEAR_SAMPLE,
        4.,
    ),
    (
        TerrainBrush {
            center: [280., 296.],
            radius: 34.,
            edit: TerrainEdit::Height { delta: 10. },
        },
        FAR_SAMPLE,
        10.,
    ),
];
const EDIT_EPOCH: u64 = 2;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LargeTerrainEditMode {
    Live,
    Held,
    Capture,
}

impl FromStr for LargeTerrainEditMode {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "live" => Ok(Self::Live),
            "held" => Ok(Self::Held),
            "capture" => Ok(Self::Capture),
            _ => Err("--large-terrain-edit-mode requires live, held, or capture"),
        }
    }
}

impl LargeTerrainEditMode {
    fn label(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Held => "held",
            Self::Capture => "capture",
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum LargeTerrainEditInput {
    Authoring,
    CookedLoose,
    CookedPack,
}

impl LargeTerrainEditInput {
    fn label(self) -> &'static str {
        match self {
            Self::Authoring => "authoring",
            Self::CookedLoose => "cooked-loose",
            Self::CookedPack => "cooked-pack",
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Step {
    BeforeNear,
    BeforeFar,
    Apply,
    AwaitEdit,
    Away,
    HeldNear,
    HeldFar,
    LiveNear,
    LiveFar,
    CaptureNear,
    CaptureFar,
}

impl Step {
    fn camera(self) -> Transform {
        match self {
            Self::BeforeFar | Self::HeldFar | Self::LiveFar | Self::CaptureFar => {
                Transform::from_xyz(254., 28., 260.).looking_at(Vec3::new(280., 4., 296.), Vec3::Y)
            }
            Self::Away => {
                Transform::from_xyz(244., 7., 260.).looking_at(Vec3::new(246., -1., 260.), Vec3::Y)
            }
            _ => {
                Transform::from_xyz(254., 7., 260.).looking_at(Vec3::new(256., -1., 260.), Vec3::Y)
            }
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::BeforeNear => "before-near",
            Self::BeforeFar => "before-far",
            Self::Apply => "apply",
            Self::AwaitEdit => "await-edit",
            Self::Away => "away",
            Self::HeldNear => "held-near",
            Self::HeldFar => "held-far",
            Self::LiveNear => "live-near",
            Self::LiveFar => "live-far",
            Self::CaptureNear => "capture-near",
            Self::CaptureFar => "capture-far",
        }
    }

    fn screenshot(self) -> Option<&'static str> {
        match self {
            Self::BeforeNear => Some("before-near.png"),
            Self::BeforeFar => Some("before-far.png"),
            Self::HeldNear => Some("held-near.png"),
            Self::HeldFar => Some("held-far.png"),
            Self::LiveNear => Some("live-near.png"),
            Self::LiveFar => Some("live-far.png"),
            Self::CaptureNear => Some("capture-near.png"),
            Self::CaptureFar => Some("capture-far.png"),
            _ => None,
        }
    }

    fn far_view(self) -> bool {
        matches!(
            self,
            Self::BeforeFar | Self::HeldFar | Self::LiveFar | Self::CaptureFar
        )
    }

    fn next_after_capture(self) -> Option<Self> {
        match self {
            Self::BeforeNear => Some(Self::BeforeFar),
            Self::BeforeFar => Some(Self::Apply),
            Self::HeldNear => Some(Self::HeldFar),
            Self::LiveNear => Some(Self::LiveFar),
            Self::CaptureNear => Some(Self::CaptureFar),
            _ => None,
        }
    }
}

enum Readback {
    Idle,
    Waiting,
    Saving(Task<Result<UVec2, String>>),
}

#[derive(Resource)]
pub(crate) struct LargeTerrainEditRoute {
    directory: PathBuf,
    mode: LargeTerrainEditMode,
    frames: BufWriter<File>,
    events: BufWriter<File>,
    started: Instant,
    previous_frame: Option<Instant>,
    step: Step,
    stable_frames: u8,
    readback: Readback,
    covered: bool,
    mixed: bool,
    baseline_heights: Option<[f32; 2]>,
}

impl LargeTerrainEditRoute {
    pub(crate) fn new(
        directory: &Path,
        index: &NativeWorld,
        mode: LargeTerrainEditMode,
        input: LargeTerrainEditInput,
        started: Instant,
    ) -> io::Result<Self> {
        if index.id != SPACE || index.spawn.space != SPACE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--large-terrain-edit-route requires the original terrain corpus",
            ));
        }
        fs::create_dir_all(directory)?;
        let mut frames = BufWriter::new(File::create(
            directory.join("large-terrain-edit-frames.csv"),
        )?);
        writeln!(
            frames,
            "frame,elapsed_ms,frame_interval_ms,checkpoint,x,y,z,qx,qy,qz,qw,room_ready,required,confirmed,coarse,fine,near_reserved,near_budget,overview_reserved,overview_budget,epoch,published,phase,near_height,far_height,west_coarse,east_coarse,west_fine,east_fine,far_material,west_visible,east_visible,far_visible,terrain_update_ms"
        )?;
        let mut events = BufWriter::new(File::create(
            directory.join("large-terrain-edit-events.csv"),
        )?);
        writeln!(
            events,
            "frame,elapsed_ms,mode,input,event,checkpoint,filename,width,height"
        )?;
        writeln!(
            events,
            "0,{:.3},{},{},opened,,,,",
            started.elapsed().as_secs_f64() * 1000.,
            mode.label(),
            input.label()
        )?;
        Ok(Self {
            directory: directory.to_owned(),
            mode,
            frames,
            events,
            started,
            previous_frame: None,
            step: if mode == LargeTerrainEditMode::Capture {
                Step::CaptureNear
            } else {
                Step::BeforeNear
            },
            stable_frames: 0,
            readback: Readback::Idle,
            covered: false,
            mixed: false,
            baseline_heights: None,
        })
    }

    pub(crate) fn camera(&self) -> Pose {
        pose(self.step.camera())
    }

    fn advance(&mut self, step: Step) {
        self.step = step;
        self.stable_frames = 0;
    }

    fn event(
        &mut self,
        frame: &Frame,
        event: &str,
        capture: Option<(&str, UVec2)>,
    ) -> io::Result<()> {
        let (name, size) = capture.unwrap_or(("", UVec2::ZERO));
        writeln!(
            self.events,
            "{},{:.3},,,{event},{},{name},{},{}",
            frame.number,
            frame.elapsed_ms,
            self.step.label(),
            size.x,
            size.y
        )
    }

    fn log_frame(&mut self, frame: &Frame) -> io::Result<()> {
        let [x, y, z] = frame.camera.translation;
        let [qx, qy, qz, qw] = frame.camera.rotation;
        let (covered, confirmed) = frame.coverage;
        let (coarse, fine) = frame.resident;
        let ((near, near_budget), (overview, overview_budget)) = frame.reservations;
        let (epoch, published, phase) = frame.status.map_or((0, 0, "idle"), |status| {
            (status.epoch, status.published, status.phase)
        });
        let [near_height, far_height] = frame
            .heights
            .map_or_else(<[String; 2]>::default, |heights| {
                heights.map(|height| height.to_string())
            });
        let [west_coarse, east_coarse, west_fine, east_fine, far] = [
            frame.seam[0].coarse,
            frame.seam[1].coarse,
            frame.seam[0].draw,
            frame.seam[1].draw,
            frame.far.draw,
        ]
        .map(|mesh| mesh.map(handle_text).unwrap_or_default());
        let [west_visible, east_visible, far_visible] = [
            frame.seam[0].visible,
            frame.seam[1].visible,
            frame.far.visible,
        ];
        writeln!(
            self.frames,
            "{},{:.3},{:.3},{},{x},{y},{z},{qx},{qy},{qz},{qw},{},{covered},{confirmed},{coarse},{fine},{near},{near_budget},{overview},{overview_budget},{epoch},{published},{phase},{near_height},{far_height},{west_coarse},{east_coarse},{west_fine},{east_fine},{far},{west_visible},{east_visible},{far_visible},{:.6}",
            frame.number,
            frame.elapsed_ms,
            frame.interval_ms,
            self.step.label(),
            frame.room_ready,
            frame.update_ms,
        )
    }

    fn request_capture(&mut self, commands: &mut Commands, name: &'static str) {
        let path = self.directory.join(name);
        self.readback = Readback::Waiting;
        commands.spawn(Screenshot::primary_window()).observe(
            move |mut capture: On<ScreenshotCaptured>, mut route: ResMut<Self>| {
                let image = std::mem::take(&mut capture.event_mut().image);
                let path = path.clone();
                route.readback = Readback::Saving(AsyncComputeTaskPool::get().spawn(async move {
                    let size = image.size();
                    let result = (|| -> Result<_, Box<dyn std::error::Error>> {
                        let rgb = image.try_into_dynamic()?.into_rgb8();
                        if !super::contains_pixel_variation(rgb.as_raw()) {
                            return Err("blank terrain readback".into());
                        }
                        rgb.save(&path)?;
                        Ok(size)
                    })();
                    result.map_err(|error| format!("{}: {error}", path.display()))
                }));
            },
        );
    }
}

#[derive(Default)]
struct Binding {
    coarse: Option<AssetId<bevy_wilderness::streamed::SurfaceMaterial>>,
    draw: Option<AssetId<bevy_wilderness::streamed::SurfaceMaterial>>,
    visible: bool,
}

struct Frame {
    number: u64,
    elapsed_ms: f64,
    interval_ms: f64,
    update_ms: f64,
    camera: Pose,
    room_ready: bool,
    coverage: (usize, usize),
    resident: (usize, usize),
    reservations: ((u64, u64), (u64, u64)),
    status: Option<TerrainEditStatus>,
    heights: Option<[f32; 2]>,
    seam: [Binding; 2],
    far: Binding,
}

impl Frame {
    fn covered(&self) -> bool {
        self.room_ready && self.coverage == (9, 9)
    }

    fn ready(&self, step: Step) -> bool {
        self.covered()
            && self.camera == pose(step.camera())
            && self.far.draw.is_some()
            && if step.far_view() {
                self.far.visible
            } else if matches!(step, Step::Away) {
                true
            } else {
                self.seam.iter().all(|binding| binding.visible)
            }
    }
}

#[derive(SystemParam)]
pub(crate) struct Observation<'w, 's> {
    camera: Single<'w, 's, (&'static Transform, &'static VisibleEntities), With<MainEye>>,
    draws: Query<'w, 's, &'static MeshMaterial3d<bevy_wilderness::streamed::SurfaceMaterial>>,
}

impl Observation<'_, '_> {
    fn binding(
        &self,
        coarse: Option<AssetId<bevy_wilderness::streamed::SurfaceMaterial>>,
        draw: Option<(Entity, AssetId<bevy_wilderness::streamed::SurfaceMaterial>)>,
    ) -> Binding {
        let (_, visible) = *self.camera;
        let draw = draw.filter(|&(entity, mesh)| {
            self.draws
                .get(entity)
                .is_ok_and(|attached| attached.id() == mesh)
        });
        Binding {
            coarse,
            draw: draw.map(|(_, mesh)| mesh),
            visible: draw
                .is_some_and(|(entity, _)| visible.get(TypeId::of::<Mesh3d>()).contains(&entity)),
        }
    }
}

#[derive(SystemParam)]
pub(crate) struct Resources<'w> {
    author: Option<ResMut<'w, Editor>>,
    index: ResMut<'w, SceneIndex>,
    stream: ResMut<'w, Stream>,
    terrain: ResMut<'w, TerrainStream>,
    meshes: ResMut<'w, MeshStream>,
    textures: ResMut<'w, TextureStream>,
}

impl Resources<'_> {
    fn settled(&self) -> bool {
        self.terrain.settled() && self.meshes.settled() && self.textures.settled()
    }

    fn flush(&mut self) -> io::Result<()> {
        self.terrain.flush()?;
        self.meshes.flush()?;
        self.textures.flush()
    }
}

pub(crate) fn drive(
    route: Res<LargeTerrainEditRoute>,
    pilot: Res<Pilot>,
    mut motion: ResMut<Motion>,
) {
    if route.camera() != pilot.pose {
        motion.0 = Some(route.step.camera());
    }
}

pub(crate) fn record(
    mut commands: Commands,
    mut route: ResMut<LargeTerrainEditRoute>,
    pilot: Res<Pilot>,
    observation: Observation,
    mut resources: Resources,
    mut exit: MessageWriter<AppExit>,
) {
    let result = record_frame(
        &mut route,
        &mut commands,
        &pilot,
        observation,
        &mut resources,
    );
    if matches!(result, Ok(false)) {
        return;
    }
    let flushed = route
        .frames
        .flush()
        .and_then(|()| route.events.flush())
        .and_then(|()| resources.flush());
    match result.and_then(|_| Ok(flushed?)) {
        Ok(()) => exit.write(AppExit::Success),
        Err(error) => {
            error!("large terrain edit {}: {error}", route.step.label());
            exit.write(AppExit::error())
        }
    };
}

fn authored_heights(editor: &Editor) -> io::Result<[f32; 2]> {
    let missing = || io::Error::other("missing original corpus terrain samples");
    let terrain = editor
        .world
        .scene(SPACE)
        .and_then(|scene| scene.terrain.as_ref())
        .ok_or_else(missing)?;
    if terrain.origin != [0.; 2] || terrain.spacing != 0.5 || terrain.dimensions != [1025; 2] {
        return Err(missing());
    }
    Ok([
        terrain.sample(NEAR_SAMPLE).ok_or_else(missing)?.height,
        terrain.sample(FAR_SAMPLE).ok_or_else(missing)?.height,
    ])
}

fn record_frame(
    route: &mut LargeTerrainEditRoute,
    commands: &mut Commands,
    pilot: &Pilot,
    observation: Observation,
    resources: &mut Resources,
) -> Result<bool, Box<dyn std::error::Error>> {
    if route.started.elapsed() > Duration::from_secs(120) {
        return Err("timed out waiting for terrain proof checkpoint".into());
    }
    if pilot.space != SPACE {
        return Err("the camera left the terrain corpus".into());
    }
    let now = Instant::now();
    let elapsed_ms = (now - route.started).as_secs_f64() * 1000.;
    let interval_ms = route
        .previous_frame
        .replace(now)
        .map_or(0., |previous| (now - previous).as_secs_f64() * 1000.);
    let terrain = &resources.terrain;
    let (camera, _) = *observation.camera;
    let camera = *camera;
    let frame = Frame {
        number: terrain.frame(),
        elapsed_ms,
        interval_ms,
        update_ms: terrain.update_duration().as_secs_f64() * 1000.,
        camera: pose(camera),
        room_ready: resources.stream.ready(SPACE),
        coverage: terrain
            .flight_coverage(SPACE, camera.translation)
            .unwrap_or_default(),
        resident: terrain.counts(SPACE),
        reservations: (terrain.reservation(), terrain.overview_reservation()),
        status: terrain.edit_status(SPACE),
        heights: resources
            .author
            .as_deref()
            .filter(|editor| {
                editor.world.scene(SPACE).is_some()
                    || resources.stream.ready(SPACE)
                    || route.baseline_heights.is_some()
            })
            .map(authored_heights)
            .transpose()?,
        seam: SEAM.map(|coord| {
            observation.binding(
                terrain.coarse_binding(SPACE, coord),
                terrain
                    .binding(SPACE, coord)
                    .filter(|_| terrain.level(SPACE, coord) == Some(TerrainLod::Fine)),
            )
        }),
        far: observation.binding(
            None,
            terrain
                .overview_binding(SPACE, FAR_LEAF)
                .and_then(|(entity, mesh, stitch)| {
                    (stitch == FAR_STITCH).then_some((entity, mesh))
                }),
        ),
    };
    route.log_frame(&frame)?;
    if !route.covered && frame.covered() {
        route.covered = true;
        route.event(&frame, "startup-coverage", None)?;
    } else if route.covered && !frame.covered() {
        return Err("camera lost confirmed local coverage".into());
    }
    if !route.mixed && frame.covered() && frame.far.draw.is_some() {
        route.mixed = true;
        route.event(&frame, "startup-mixed-cut", None)?;
    }
    if frame.status.is_some_and(|status| status.phase == "failed") {
        return Err("terrain edit failed".into());
    }
    if !frame.ready(route.step) || !resources.settled() {
        route.stable_frames = 0;
        if !matches!(route.readback, Readback::Idle) {
            return Err("camera or terrain became unstable during readback".into());
        }
        return Ok(false);
    }

    match route.step {
        Step::Apply => {
            let editor = resources
                .author
                .as_deref_mut()
                .ok_or("editor is unavailable")?;
            route.baseline_heights = frame.heights;
            for (brush, _, _) in BRUSHES {
                if !editor.apply_terrain(SPACE, brush, &mut resources.index, &mut resources.stream)
                {
                    return Err("brush did not change authored terrain".into());
                }
            }
            route.event(&frame, "applied", None)?;
            route.advance(Step::AwaitEdit);
            return Ok(false);
        }
        Step::AwaitEdit => {
            let Some(status) = frame.status else {
                return Ok(false);
            };
            if status.epoch != EDIT_EPOCH {
                return Err(
                    format!("expected edit epoch {EDIT_EPOCH}, got {}", status.epoch).into(),
                );
            }
            let held = route.mode == LargeTerrainEditMode::Held;
            if held && status.published != 0 {
                return Err("budget-held edit published terrain".into());
            }
            if !held && status.phase == "held" {
                return Err("ordinary edit unexpectedly held by budget".into());
            }
            if (held && status.phase == "held") || (!held && status.published == EDIT_EPOCH) {
                let baseline = route.baseline_heights.ok_or("missing authored baseline")?;
                let expected = std::array::from_fn(|i| baseline[i] + BRUSHES[i].2);
                if frame.heights != Some(expected) {
                    return Err("brush result disagrees with the authored sample heights".into());
                }
                if !resources
                    .author
                    .as_deref_mut()
                    .ok_or("editor is unavailable")?
                    .request_or_poll_save()?
                {
                    return Ok(false);
                }
                route.event(&frame, "saved", None)?;
                route.advance(if held { Step::Away } else { Step::LiveNear });
            }
            return Ok(false);
        }
        Step::Away => {
            route.event(&frame, "moved", None)?;
            route.advance(Step::HeldNear);
            return Ok(false);
        }
        _ => {}
    }

    let name = route
        .step
        .screenshot()
        .ok_or("missing capture checkpoint")?;
    match &mut route.readback {
        Readback::Idle => {
            route.stable_frames += 1;
            // Let the matching camera and draw bindings reach the rendered window.
            if route.stable_frames == 3 {
                route.event(&frame, "capture-requested", Some((name, UVec2::ZERO)))?;
                route.request_capture(commands, name);
            }
        }
        Readback::Waiting => {}
        Readback::Saving(task) => {
            if let Some(result) = block_on(poll_once(task)) {
                route.event(&frame, "readback", Some((name, result?)))?;
                route.readback = Readback::Idle;
                if let Some(next) = route.step.next_after_capture() {
                    route.advance(next);
                } else {
                    route.event(&frame, "completed", None)?;
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}
