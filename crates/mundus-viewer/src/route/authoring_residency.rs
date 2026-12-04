use crate::{
    Pilot, SceneIndex,
    editor::Editor,
    geometry::handle_text,
    pose,
    stream::{PlacementIdentity, Stream},
    terrain::TerrainStream,
};
use bevy::{
    app::AppExit,
    ecs::system::SystemParam,
    prelude::*,
    render::view::screenshot::{Screenshot, ScreenshotCaptured},
};
use mundus_world::{NativeWorld, Pose, TerrainBrush, TerrainEdit, TerrainSample};
use std::{
    error::Error,
    fs::{self, File},
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const COURTYARD: &str = "courtyard";
const OBSERVATORY: &str = "observatory";
const SAMPLE: [u32; 2] = [16, 16];
const SEAM: [[u32; 2]; 4] = [[0, 0], [1, 0], [0, 1], [1, 1]];
const HISTORY_FRAMES: u64 = 3;

type SeamMaterials = [AssetId<bevy_wilderness::streamed::SurfaceMaterial>; 4];

#[derive(Clone, Copy, Debug)]
enum Step {
    Startup,
    StartupReadback,
    CancelRequest,
    CancelReturn { discarded: u32 },
    Visit,
    Edited { before: SeamMaterials },
    AwayUndo,
    HoldUndo { requested: u32, frame: u64 },
    ReturnUndo,
    AwayRedo,
    HoldRedo { requested: u32, frame: u64 },
    ReturnRedo,
    Save,
    Inherited,
}

#[derive(Default)]
enum Readback {
    #[default]
    Idle,
    Waiting,
    Captured(Result<bool, String>),
}

#[derive(Resource)]
pub(crate) struct AuthoringResidencyRoute {
    directory: PathBuf,
    events: BufWriter<File>,
    started: Instant,
    step: Step,
    readback: Readback,
    reopen: bool,
    annex: usize,
    visit_count: usize,
    inherited: String,
    spawn: Pose,
}

impl AuthoringResidencyRoute {
    pub(crate) fn new(
        directory: &Path,
        index: &NativeWorld,
        started: Instant,
        reopen: bool,
    ) -> io::Result<Self> {
        let total = index.spaces.len();
        if index.id != "portal-lab"
            || index.spawn.space != COURTYARD
            || !matches!(total, 8 | 128)
            || !index.spaces.iter().any(|space| space.id == OBSERVATORY)
            || !(0..total - 2).all(|number| {
                let id = annex_name(number);
                index.spaces.iter().any(|space| space.id == id)
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "authoring residency proof requires the original 8- or 128-space corpus",
            ));
        }
        fs::create_dir_all(directory)?;
        let mut events = BufWriter::new(File::create(
            directory.join("authoring-residency-proof.csv"),
        )?);
        writeln!(
            events,
            "frame,elapsed_ms,event,camera,subject,requests,discarded,resident_scenes,resident_terrain_bytes,coarse,fine,height_bits,material,seam_materials"
        )?;
        writeln!(
            events,
            "0,{:.3},opened,{COURTYARD},,0,0,0,0,0,0,,,",
            started.elapsed().as_secs_f64() * 1000.
        )?;
        Ok(Self {
            directory: directory.to_owned(),
            events,
            started,
            step: Step::Startup,
            readback: Readback::default(),
            reopen,
            annex: 0,
            visit_count: (total - 3).min(24),
            inherited: annex_name(total - 3),
            spawn: index.spawn.pose,
        })
    }

    fn log(
        &mut self,
        world: &RouteWorld,
        event: &str,
        subject: &str,
        view: Option<AnnexView>,
    ) -> io::Result<()> {
        let (coarse, fine) = world.terrain.counts(&world.pilot.space);
        write!(
            self.events,
            "{},{:.3},{event},{},{subject},{},{},{},{},{coarse},{fine},",
            world.terrain.frame(),
            self.started.elapsed().as_secs_f64() * 1000.,
            world.pilot.space,
            world.stream.requested,
            world.stream.discarded,
            world.editor.world.resident_scene_count(),
            world.editor.world.resident_terrain_sample_bytes(),
        )?;
        if let Some(view) = view {
            let materials = view.materials.map(handle_text).join("|");
            writeln!(
                self.events,
                "{:08x},{},{materials}",
                view.sample.height.to_bits(),
                view.sample.material,
            )
        } else {
            writeln!(self.events, ",,")
        }
    }

    fn capture(&mut self, commands: &mut Commands, name: &str) -> Result<bool, String> {
        match std::mem::take(&mut self.readback) {
            Readback::Idle => {
                let path = self.directory.join(format!("{name}.png"));
                self.readback = Readback::Waiting;
                commands.spawn(Screenshot::primary_window()).observe(
                    move |capture: On<ScreenshotCaptured>, mut route: ResMut<Self>| {
                        let result = (|| -> Result<bool, Box<dyn Error>> {
                            let rgb = capture.image.clone().try_into_dynamic()?.into_rgb8();
                            if !super::contains_pixel_variation(rgb.as_raw()) {
                                return Ok(false);
                            }
                            rgb.save(&path)?;
                            Ok(true)
                        })();
                        route.readback = Readback::Captured(
                            result.map_err(|error| format!("{}: {error}", path.display())),
                        );
                    },
                );
                Ok(false)
            }
            Readback::Waiting => {
                self.readback = Readback::Waiting;
                Ok(false)
            }
            Readback::Captured(result) => result,
        }
    }
}

fn annex_name(number: usize) -> String {
    format!("annex-{number:03}")
}

fn annex_pose() -> Pose {
    pose(Transform::from_xyz(8., 8., 12.).looking_at(Vec3::new(8., 0., 8.), Vec3::Y))
}

fn height_delta(number: usize) -> f32 {
    [1., 1.25, 1.5, 1.75][number % 4]
}

#[derive(Clone, Copy)]
struct AnnexView {
    sample: TerrainSample,
    materials: SeamMaterials,
}

#[derive(SystemParam)]
pub(crate) struct RouteWorld<'w, 's> {
    editor: ResMut<'w, Editor>,
    index: ResMut<'w, SceneIndex>,
    pilot: ResMut<'w, Pilot>,
    stream: ResMut<'w, Stream>,
    terrain: ResMut<'w, TerrainStream>,
    markers: Query<
        'w,
        's,
        (
            &'static PlacementIdentity,
            &'static Transform,
            &'static Mesh3d,
        ),
    >,
}

impl RouteWorld<'_, '_> {
    fn travel(&mut self, space: &str, camera: Pose) {
        self.pilot.space.clear();
        self.pilot.space.push_str(space);
        self.pilot.pose = camera;
    }

    fn annex_view(&self, space: &str) -> Result<Option<AnnexView>, String> {
        if !self.stream.ready(space) {
            return Ok(None);
        }
        let Some(terrain) = self
            .editor
            .world
            .scene(space)
            .and_then(|scene| scene.terrain.as_ref())
        else {
            return Err(format!("ready {space} lacks authored terrain"));
        };
        if terrain.dimensions != [257; 2] || terrain.origin != [0.; 2] || terrain.spacing != 0.5 {
            return Err(format!("{space} has unexpected terrain layout"));
        }
        let sample = terrain.sample(SAMPLE).ok_or("missing seam sample")?;
        let [Some(a), Some(b), Some(c), Some(d)] =
            SEAM.map(|page| self.terrain.coarse_binding(space, page))
        else {
            return Ok(None);
        };
        Ok(Some(AnnexView {
            sample,
            materials: [a, b, c, d],
        }))
    }

    fn require_absent(&self, space: &str) -> Result<(), String> {
        if self.editor.world.scene(space).is_some()
            || self.stream.resident_names().any(|name| name == space)
            || self.stream.loading() == Some(space)
        {
            return Err(format!(
                "{space} must be evicted and have no pending request"
            ));
        }
        Ok(())
    }

    fn require_offscreen(&self, space: &str, requested: u32) -> Result<(), String> {
        self.require_absent(space)?;
        if self.pilot.space != COURTYARD
            || !self.stream.ready(COURTYARD)
            || self.stream.loading().is_some()
            || self.stream.requested != requested
        {
            return Err(format!(
                "scene demand changed while editing evicted {space}"
            ));
        }
        Ok(())
    }
}

pub(crate) fn record(
    mut commands: Commands,
    mut route: ResMut<AuthoringResidencyRoute>,
    mut world: RouteWorld,
    mut exit: MessageWriter<AppExit>,
) {
    let result = record_step(&mut route, &mut world, &mut commands);
    if matches!(result, Ok(false)) {
        return;
    }
    let flushed = route.events.flush().and_then(|()| world.terrain.flush());
    match result.and_then(|_| Ok(flushed?)) {
        Ok(()) => exit.write(AppExit::Success),
        Err(error) => {
            error!("authoring residency {:?}: {error}", route.step);
            exit.write(AppExit::error())
        }
    };
}

fn record_step(
    route: &mut AuthoringResidencyRoute,
    world: &mut RouteWorld,
    commands: &mut Commands,
) -> Result<bool, Box<dyn Error>> {
    if route.started.elapsed() > Duration::from_secs(300) {
        return Err("timed out waiting for authoring residency checkpoint".into());
    }
    let resident = world.editor.world.resident_scene_count();
    if resident > 1 || world.stream.resident_names().count() != resident {
        return Err(
            "expected at most one matching editor and renderer scene with portal closed".into(),
        );
    }
    let annex = annex_name(route.annex);
    let delta = height_delta(route.annex);
    let frame = world.terrain.frame();
    match route.step {
        Step::Startup if world.stream.ready(COURTYARD) => {
            if resident != 1 || world.stream.requested != 1 || world.stream.loading().is_some() {
                return Err("startup must admit only the courtyard".into());
            }
            route.log(world, "startup-ready", COURTYARD, None)?;
            route.step = Step::StartupReadback;
        }
        Step::StartupReadback => {
            if !route.capture(commands, "startup")? {
                return Ok(false);
            }
            route.log(world, "startup-readback", COURTYARD, None)?;
            world.travel(&annex, annex_pose());
            route.step = if route.reopen {
                Step::Visit
            } else {
                Step::CancelRequest
            };
        }
        Step::CancelRequest if world.stream.loading() == Some(annex.as_str()) => {
            if world.editor.world.scene(&annex).is_some() {
                return Err("annex was admitted before cancellation".into());
            }
            route.log(world, "cancel-request", &annex, None)?;
            route.step = Step::CancelReturn {
                discarded: world.stream.discarded,
            };
            world.travel(COURTYARD, route.spawn);
        }
        Step::CancelReturn { discarded } => {
            if world.editor.world.scene(&annex).is_some()
                || world.stream.resident_names().any(|space| space == annex)
            {
                return Err(
                    "cancelled annex was published after returning to the courtyard".into(),
                );
            }
            if world.stream.ready(COURTYARD) {
                if world.stream.discarded != discarded + 1 {
                    return Err("cancelled annex did not drain exactly once".into());
                }
                route.log(world, "cancel-drained", &annex, None)?;
                world.travel(&annex, annex_pose());
                route.step = Step::Visit;
            }
        }
        Step::Visit => {
            let Some(view) = world.annex_view(&annex)? else {
                return Ok(false);
            };
            if !world.terrain.settled() {
                return Ok(false);
            }
            let last = route.annex + 1 == route.visit_count;
            if route.reopen {
                check_height(view, delta)?;
                if last && !route.capture(commands, "reopened-edit")? {
                    return Ok(false);
                }
                route.log(world, "reopened", &annex, Some(view))?;
                if last {
                    world.travel(&route.inherited, annex_pose());
                    route.step = Step::Inherited;
                } else {
                    route.annex += 1;
                    world.travel(&annex_name(route.annex), annex_pose());
                }
            } else {
                check_height(view, 0.)?;
                if last && !route.capture(commands, "before-edit")? {
                    return Ok(false);
                }
                route.log(world, "visit", &annex, Some(view))?;
                let brush = TerrainBrush {
                    center: [8., 8.],
                    radius: 0.25,
                    edit: TerrainEdit::Height { delta },
                };
                if !world
                    .editor
                    .apply_terrain(&annex, brush, &mut world.index, &mut world.stream)
                {
                    return Err(format!("height brush made no change in {annex}").into());
                }
                route.step = Step::Edited {
                    before: view.materials,
                };
            }
        }
        Step::Edited { before } => {
            let Some(view) = world.annex_view(&annex)? else {
                return Ok(false);
            };
            check_height(view, delta)?;
            let status = world
                .terrain
                .edit_status(&annex)
                .ok_or("missing terrain edit status")?;
            if status.phase == "failed" {
                return Err(format!("terrain edit failed in {annex}").into());
            }
            let swapped = view
                .materials
                .into_iter()
                .zip(before)
                .filter(|(now, old)| now != old)
                .count();
            if swapped != 0 && swapped != SEAM.len() {
                return Err(format!("partial GPU seam replacement in {annex}").into());
            }
            if status.published == 0 || status.published != status.epoch || !world.terrain.settled()
            {
                return Ok(false);
            }
            if swapped != SEAM.len() {
                return Err(format!(
                    "terrain edit did not replace all four seam materials in {annex}"
                )
                .into());
            }
            let last = route.annex + 1 == route.visit_count;
            if last && !route.capture(commands, "live-edit")? {
                return Ok(false);
            }
            route.log(world, "edited", &annex, Some(view))?;
            if last {
                world.travel(COURTYARD, route.spawn);
                route.step = Step::AwayUndo;
            } else {
                route.annex += 1;
                world.travel(&annex_name(route.annex), annex_pose());
                route.step = Step::Visit;
            }
        }
        Step::AwayUndo | Step::AwayRedo if world.stream.ready(COURTYARD) => {
            let undo = matches!(route.step, Step::AwayUndo);
            let requested = world.stream.requested;
            world.require_offscreen(&annex, requested)?;
            route.log(
                world,
                if undo { "undo-before" } else { "redo-before" },
                &annex,
                None,
            )?;
            let changed = if undo {
                world.editor.undo(&mut world.index, &mut world.stream)
            } else {
                world.editor.redo(&mut world.index, &mut world.stream)
            };
            if !changed {
                return Err(
                    format!("offscreen history operation made no change in {annex}").into(),
                );
            }
            world.require_offscreen(&annex, requested)?;
            route.step = if undo {
                Step::HoldUndo { requested, frame }
            } else {
                Step::HoldRedo { requested, frame }
            };
        }
        Step::HoldUndo {
            requested,
            frame: issued,
        }
        | Step::HoldRedo {
            requested,
            frame: issued,
        } => {
            world.require_offscreen(&annex, requested)?;
            if frame >= issued + HISTORY_FRAMES {
                let undo = matches!(route.step, Step::HoldUndo { .. });
                route.log(
                    world,
                    if undo { "undo-after" } else { "redo-after" },
                    &annex,
                    None,
                )?;
                world.travel(&annex, annex_pose());
                route.step = if undo {
                    Step::ReturnUndo
                } else {
                    Step::ReturnRedo
                };
            }
        }
        Step::ReturnUndo | Step::ReturnRedo => {
            let Some(view) = world.annex_view(&annex)? else {
                return Ok(false);
            };
            if !world.terrain.settled() {
                return Ok(false);
            }
            let undo = matches!(route.step, Step::ReturnUndo);
            let (event, screenshot, expected) = if undo {
                ("undo-revisit", "undo-revisit", 0.)
            } else {
                ("redo-revisit", "redo-revisit", delta)
            };
            check_height(view, expected)?;
            if !route.capture(commands, screenshot)? {
                return Ok(false);
            }
            route.log(world, event, &annex, Some(view))?;
            world.travel(COURTYARD, route.spawn);
            route.step = if undo { Step::AwayRedo } else { Step::Save };
        }
        Step::Save if world.stream.ready(COURTYARD) => {
            world.require_absent(&annex)?;
            world.require_absent(&route.inherited)?;
            if !world.editor.request_or_poll_save()? {
                return Ok(false);
            }
            let inherited = route.inherited.clone();
            route.log(world, "saved", &inherited, None)?;
            return Ok(true);
        }
        Step::Inherited => {
            let inherited = route.inherited.clone();
            let Some(view) = world.annex_view(&inherited)? else {
                return Ok(false);
            };
            check_height(view, -0.)?;
            let attached = world.markers.iter().any(|(identity, transform, _)| {
                identity.space.as_ref() == inherited
                    && identity.record.id == "marker"
                    && identity.record.pose.translation == [8.5, 1., 8.]
                    && transform.translation == Vec3::new(8.5, 1., 8.)
            });
            if !attached {
                return Err("reopened inherited marker is missing or at the wrong pose".into());
            }
            if !world.terrain.settled() || !route.capture(commands, "inherited")? {
                return Ok(false);
            }
            route.log(world, "inherited", &inherited, Some(view))?;
            return Ok(true);
        }
        _ => {}
    }
    Ok(false)
}

fn check_height(view: AnnexView, expected: f32) -> Result<(), String> {
    if view.sample.height.to_bits() == expected.to_bits() {
        return Ok(());
    }
    Err(format!(
        "expected seam height {expected} ({:08x}), got {} ({:08x})",
        expected.to_bits(),
        view.sample.height,
        view.sample.height.to_bits()
    ))
}
