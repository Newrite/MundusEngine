use std::{
    any::TypeId,
    collections::BTreeMap,
    fs::{self, File},
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use bevy::{
    app::AppExit,
    asset::UntypedAssetId,
    camera::visibility::VisibleEntities,
    ecs::system::SystemParam,
    math::Affine3A,
    pbr::StaticMeshInstances,
    prelude::*,
    render::view::screenshot::{Screenshot, ScreenshotCaptured},
};
use mundus_world::{NativeWorld, Placement, Pose, TerrainBrush, TerrainEdit, TerrainLod};

use super::{
    contains_pixel_variation,
    terrain::{PAGES, SHARED_EDGE, TerrainView},
};
use crate::{
    Pilot, SceneIndex,
    editor::Editor,
    geometry::MeshStream,
    pose,
    render::Surface,
    stream::{PlacementIdentity, Stream},
    terrain::{TerrainStream, edit::TerrainEditStatus},
    texture::TextureStream,
};

const SPACE: &str = "courtyard";
const BRUSH: TerrainBrush = TerrainBrush {
    center: [6.0, 5.0],
    radius: 0.75,
    edit: TerrainEdit::Height { delta: 0.5 },
};
const SEAM_SAMPLE: [u32; 2] = [24, 16];
const COMMANDS: u64 = 4;

struct Readback {
    size: (u32, u32),
    garden: Vec<[u8; 3]>,
    elapsed: Duration,
}

#[derive(Clone, Copy, Debug)]
enum Step {
    Baseline,
    Before,
    WaitForFirst,
    Undo,
    Redo,
    WaitForFinal,
    After,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Draw {
    entity: Entity,
    mesh: AssetId<Mesh>,
    material: UntypedAssetId,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Page {
    draw: Draw,
    coarse: AssetId<bevy_wilderness::streamed::SurfaceMaterial>,
    lod: TerrainLod,
}

#[derive(PartialEq)]
enum PlacementMembers {
    Singleton(Arc<Placement>),
    Batch(Arc<[Affine3A]>),
}

#[derive(PartialEq)]
struct PlacementDraw {
    draw: Draw,
    parent: Entity,
    members: PlacementMembers,
}

struct Coverage {
    root: Entity,
    revision: u64,
    pages: [Page; PAGES.len()],
    placements: BTreeMap<Entity, PlacementDraw>,
}

type TerrainDrawQuery = (
    &'static Mesh3d,
    AnyOf<(
        &'static MeshMaterial3d<StandardMaterial>,
        &'static MeshMaterial3d<bevy_wilderness::streamed::SurfaceMaterial>,
    )>,
    &'static ChildOf,
);

type PlacementDrawQuery = (
    &'static Mesh3d,
    &'static MeshMaterial3d<StandardMaterial>,
    &'static ChildOf,
    Option<&'static PlacementIdentity>,
    Option<&'static StaticMeshInstances>,
);

#[derive(SystemParam)]
pub(crate) struct Observation<'w, 's> {
    surface: Res<'w, Surface>,
    visible: Query<'w, 's, &'static VisibleEntities>,
    terrain_draws: Query<'w, 's, TerrainDrawQuery>,
    placement_draws: Query<'w, 's, PlacementDrawQuery>,
}

impl Observation<'_, '_> {
    fn coverage(
        &self,
        pilot: &Pilot,
        stream: &Stream,
        terrain: &TerrainStream,
    ) -> Option<Coverage> {
        if pilot.space != SPACE || !stream.ready(SPACE) || self.surface.active {
            return None;
        }
        let (_, root, revision, _) = stream.terrain_rooms().find(|(name, ..)| *name == SPACE)?;
        let visible = self.visible.get(self.surface.main_camera).ok()?;
        if terrain.counts(SPACE).0 != PAGES.len() || revision != stream.room_revision(SPACE) {
            return None;
        }
        let mut pages = Vec::with_capacity(PAGES.len());
        for coord in PAGES {
            let (entity, expected) = terrain.binding(SPACE, coord)?;
            let (attached, materials, child) = self.terrain_draws.get(entity).ok()?;
            let (None, Some(wilderness)) = materials else {
                return None;
            };
            let material = wilderness.id().untyped();
            let mesh = attached.id();
            if child.parent() != root
                || wilderness.id() != expected
                || (SHARED_EDGE.contains(&coord)
                    && !visible.get(TypeId::of::<Mesh3d>()).contains(&entity))
            {
                return None;
            }
            pages.push(Page {
                draw: Draw {
                    entity,
                    mesh,
                    material,
                },
                coarse: terrain.coarse_binding(SPACE, coord)?,
                lod: terrain.level(SPACE, coord)?,
            });
        }
        let mut placements = BTreeMap::new();
        for (entity, mesh, material) in stream.placement_draws(SPACE) {
            let Some(mesh) = mesh else { continue };
            let (attached_mesh, attached_material, child, identity, instances) =
                self.placement_draws.get(entity).ok()?;
            if mesh != attached_mesh.id() || material != attached_material.id().untyped() {
                return None;
            }
            let members = match (identity, instances) {
                (Some(identity), None) if identity.space.as_ref() == SPACE => {
                    PlacementMembers::Singleton(identity.record.clone())
                }
                (None, Some(instances)) => {
                    PlacementMembers::Batch(instances.pose_lifetime().upgrade()?)
                }
                _ => return None,
            };
            placements.insert(
                entity,
                PlacementDraw {
                    draw: Draw {
                        entity,
                        mesh,
                        material,
                    },
                    parent: child.parent(),
                    members,
                },
            );
        }
        if placements.is_empty() {
            return None;
        }
        Some(Coverage {
            root,
            revision,
            pages: pages.try_into().ok()?,
            placements,
        })
    }
}

#[derive(Resource)]
pub(crate) struct TerrainEditRoute {
    directory: PathBuf,
    trace: BufWriter<File>,
    started: Instant,
    previous_frame: Instant,
    step: Step,
    expect_hold: bool,
    baseline: Option<Coverage>,
    initial_height: f32,
    issued: u64,
    handoff: Option<[AssetId<bevy_wilderness::streamed::SurfaceMaterial>; SHARED_EDGE.len()]>,
    capture_pending: bool,
    readback: Option<Result<Readback, String>>,
    before: Option<Readback>,
}

impl TerrainEditRoute {
    pub(crate) fn new(
        directory: &Path,
        index: &NativeWorld,
        expect_hold: bool,
    ) -> io::Result<Self> {
        if index.id != "portal-lab" || index.spawn.space != SPACE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--terrain-edit-route requires the authored Portal Lab courtyard",
            ));
        }
        fs::create_dir_all(directory)?;
        let mut trace = BufWriter::new(File::create(directory.join("terrain-edit-frames.csv"))?);
        writeln!(
            trace,
            "elapsed_ms,frame_interval_ms,step,room_ready,room_root,room_revision,epoch,published,phase,discarded,in_flight,gpu_reserved_bytes,gpu_budget,seam_height,placement_count,0-0,1-0,2-0,0-1,1-1,2-1"
        )?;
        let now = Instant::now();
        Ok(Self {
            directory: directory.to_owned(),
            trace,
            started: now,
            previous_frame: now,
            step: Step::Baseline,
            expect_hold,
            baseline: None,
            initial_height: 0.0,
            issued: 0,
            handoff: None,
            capture_pending: false,
            readback: None,
            before: None,
        })
    }

    pub(crate) fn camera(&self) -> Pose {
        pose(TerrainView::camera())
    }

    fn capture(&mut self, commands: &mut Commands, name: &str) -> Result<Option<Readback>, String> {
        if let Some(readback) = self.readback.take() {
            return readback.map(Some);
        }
        if self.capture_pending {
            return Ok(None);
        }
        let path = self.directory.join(name);
        self.capture_pending = true;
        commands.spawn(Screenshot::primary_window()).observe(
            move |capture: On<ScreenshotCaptured>, mut route: ResMut<Self>| {
                route.capture_pending = false;
                let result = (|| -> Result<_, String> {
                    let rgb = capture
                        .image
                        .clone()
                        .try_into_dynamic()
                        .map_err(|error| error.to_string())?
                        .to_rgb8();
                    if !contains_pixel_variation(rgb.as_raw()) {
                        return Ok(None);
                    }
                    rgb.save(&path).map_err(|error| error.to_string())?;
                    let (width, height) = rgb.dimensions();
                    // Crop the garden at this fixed camera, scaled to the physical render size.
                    let x = (340 * width / 960)..(790 * width / 960);
                    let y = (285 * height / 600)..(475 * height / 600);
                    let garden = y
                        .flat_map(|row| x.clone().map(move |column| (column, row)))
                        .map(|(column, row)| rgb.get_pixel(column, row).0)
                        .collect();
                    Ok(Some(Readback {
                        size: (width, height),
                        garden,
                        elapsed: route.started.elapsed(),
                    }))
                })();
                match result {
                    Ok(value) => route.readback = value.map(Ok),
                    Err(error) => {
                        route.readback = Some(Err(format!("{}: {error}", path.display())))
                    }
                }
            },
        );
        Ok(None)
    }

    fn log_frame(
        &mut self,
        coverage: &Coverage,
        status: Option<TerrainEditStatus>,
        (reserved, budget): (u64, u64),
        height: f32,
    ) -> io::Result<()> {
        let now = Instant::now();
        let elapsed = (now - self.started).as_secs_f64() * 1000.;
        let interval = (now - self.previous_frame).as_secs_f64() * 1000.;
        self.previous_frame = now;
        let (epoch, published, phase, discarded, in_flight) =
            status.map_or((0, 0, "idle", 0, false), |status| {
                (
                    status.epoch,
                    status.published,
                    status.phase,
                    status.discarded,
                    status.in_flight,
                )
            });
        write!(
            self.trace,
            "{elapsed:.3},{interval:.3},{:?},true,\"{:?}\",{},{epoch},{published},{phase},{discarded},{in_flight},{reserved},{budget},{height},{}",
            self.step,
            coverage.root,
            coverage.revision,
            coverage
                .placements
                .values()
                .map(|placement| match &placement.members {
                    PlacementMembers::Singleton(_) => 1,
                    PlacementMembers::Batch(poses) => poses.len(),
                })
                .sum::<usize>(),
        )?;
        for page in coverage.pages {
            write!(
                self.trace,
                ",\"{:?}|{}|{}|{}|{:?}\"",
                page.draw.entity,
                crate::geometry::handle_text(page.coarse),
                crate::geometry::handle_text(page.draw.mesh),
                crate::geometry::handle_text(
                    page.draw
                        .material
                        .typed::<bevy_wilderness::streamed::SurfaceMaterial>()
                ),
                page.lod,
            )?;
        }
        writeln!(self.trace)
    }

    fn check_coverage(
        &mut self,
        coverage: &Coverage,
        status: Option<TerrainEditStatus>,
    ) -> Result<(), String> {
        let baseline = self.baseline.as_ref().ok_or("missing baseline coverage")?;
        if coverage.root != baseline.root
            || coverage.revision != baseline.revision
            || coverage.placements != baseline.placements
        {
            return Err(
                "room root, revision or placement bindings changed during terrain edit".into(),
            );
        }
        let mut seam = Vec::with_capacity(SHARED_EDGE.len());
        let mut changed = 0;
        for ((coord, old), new) in PAGES.into_iter().zip(baseline.pages).zip(coverage.pages) {
            if SHARED_EDGE.contains(&coord) {
                if old.draw.entity != new.draw.entity {
                    return Err(format!("page {coord:?} lost its original entity"));
                }
                if old.coarse != new.coarse {
                    changed += 1;
                } else if new != old
                    && (new.lod != TerrainLod::Coarse || new.draw.material != old.coarse.untyped())
                {
                    return Err(format!(
                        "page {coord:?} changed its visible binding before handoff"
                    ));
                }
                seam.push(new);
            } else if old != new {
                return Err(format!("unaffected terrain page {coord:?} changed binding"));
            }
        }
        let published = status.map_or(0, |status| status.published);
        match (changed, self.handoff) {
            (0, None) if published == 0 => {}
            (2, None) if !self.expect_hold && self.issued == COMMANDS && published == COMMANDS => {
                if !seam.iter().all(|page| {
                    page.lod == TerrainLod::Coarse && page.draw.material == page.coarse.untyped()
                }) {
                    return Err(
                        "edited pages did not bind confirmed coarse meshes at handoff".into(),
                    );
                }
                self.handoff = Some([seam[0].coarse, seam[1].coarse]);
                info!(
                    "terrain edit handoff after {:.3} ms (epoch {published})",
                    self.started.elapsed().as_secs_f64() * 1000.
                );
            }
            (2, Some(meshes))
                if published == COMMANDS && meshes == [seam[0].coarse, seam[1].coarse] => {}
            _ => {
                return Err(format!(
                    "expected one atomic swap of both seam pages after redo, got {changed} changes at epoch {published}",
                ));
            }
        }
        Ok(())
    }
}

#[derive(SystemParam)]
pub(crate) struct EditRouteResources<'w> {
    editor: ResMut<'w, Editor>,
    index: ResMut<'w, SceneIndex>,
    stream: ResMut<'w, Stream>,
    terrain: ResMut<'w, TerrainStream>,
    textures: ResMut<'w, TextureStream>,
    geometry: ResMut<'w, MeshStream>,
}

impl EditRouteResources<'_> {
    fn settled(&self) -> bool {
        self.terrain.settled() && self.textures.settled() && self.geometry.settled()
    }

    fn flush(&mut self) -> io::Result<()> {
        self.terrain.flush()?;
        self.textures.flush()?;
        self.geometry.flush()
    }
}

pub(crate) fn record(
    mut commands: Commands,
    mut route: ResMut<TerrainEditRoute>,
    pilot: Res<Pilot>,
    observation: Observation,
    mut resources: EditRouteResources,
    mut exit: MessageWriter<AppExit>,
) {
    match record_frame(
        &mut route,
        &mut commands,
        &pilot,
        observation,
        &mut resources,
    ) {
        Ok(true) => {
            info!("terrain edit route passed");
            exit.write(AppExit::Success);
        }
        Ok(false) => {}
        Err(error) => {
            let _ = route.trace.flush();
            let _ = resources.flush();
            error!("terrain edit route {:?}: {error}", route.step);
            exit.write(AppExit::error());
        }
    }
}

fn record_frame(
    route: &mut TerrainEditRoute,
    commands: &mut Commands,
    pilot: &Pilot,
    observation: Observation,
    resources: &mut EditRouteResources,
) -> Result<bool, String> {
    if route.started.elapsed() > Duration::from_secs(120) {
        return Err("timed out waiting for proof checkpoint".into());
    }
    let coverage = observation.coverage(pilot, &resources.stream, &resources.terrain);
    if route.baseline.is_none() && (!resources.settled() || coverage.is_none()) {
        return Ok(false);
    }
    let coverage =
        coverage.ok_or("courtyard terrain lost room readiness or rendered seam coverage")?;
    let settled = resources.settled();
    let status = resources.terrain.edit_status(SPACE);
    let reservation = resources.terrain.reservation();
    if reservation.0 > reservation.1 {
        return Err(format!(
            "terrain reservation exceeds GPU budget: {reservation:?}"
        ));
    }
    let editor = &mut resources.editor;
    let height = editor
        .world
        .scene(SPACE)
        .and_then(|scene| scene.terrain.as_ref())
        .and_then(|terrain| terrain.sample(SEAM_SAMPLE))
        .ok_or("missing authored seam sample")?
        .height;
    route
        .log_frame(&coverage, status, reservation, height)
        .map_err(|error| error.to_string())?;

    if route.baseline.is_none() {
        route.initial_height = height;
        route.baseline = Some(coverage);
        route.step = Step::Before;
        return Ok(false);
    }
    route.check_coverage(&coverage, status)?;
    if pilot.pose != route.camera() {
        return Err("camera moved away from the seam during terrain edit".into());
    }
    if let Some(status) = status {
        if status.epoch != route.issued {
            return Err(format!(
                "terrain edit did not forward command {}: got epoch {}",
                route.issued, status.epoch,
            ));
        }
        if status.phase == "failed" || (status.phase == "held" && !route.expect_hold) {
            return Err(format!(
                "terrain edit epoch {} is {}",
                status.epoch, status.phase
            ));
        }
    } else if route.issued > 0 {
        return Err("terrain stream lost the active edit generation".into());
    }

    let raised = route.initial_height + 0.5;
    let expected_height = match route.issued {
        0 => route.initial_height,
        1 | 3 => raised,
        _ => raised + 0.5,
    };
    if height != expected_height {
        return Err(format!(
            "expected authored seam height {expected_height}, got {height}"
        ));
    }

    let changed = match route.step {
        Step::Before => {
            let Some(readback) = route.capture(commands, "terrain-edit-before.png")? else {
                return Ok(false);
            };
            info!(
                "terrain edit before readback {:.3} ms",
                readback.elapsed.as_secs_f64() * 1000.
            );
            route.before = Some(readback);
            route.step = Step::WaitForFirst;
            editor.apply_terrain(SPACE, BRUSH, &mut resources.index, &mut resources.stream)
        }
        Step::WaitForFirst
            if status.is_some_and(|status| status.in_flight || status.phase == "held") =>
        {
            route.step = Step::Undo;
            editor.apply_terrain(SPACE, BRUSH, &mut resources.index, &mut resources.stream)
        }
        Step::Undo => {
            route.step = Step::Redo;
            editor.undo(&mut resources.index, &mut resources.stream)
        }
        Step::Redo => {
            route.step = Step::WaitForFinal;
            editor.redo(&mut resources.index, &mut resources.stream)
        }
        Step::WaitForFinal => {
            let applied = if route.expect_hold {
                status.is_some_and(|status| status.phase == "held")
            } else {
                route.handoff.is_some() && status.is_some_and(|status| status.discarded > 0)
            };
            if applied && editor.request_or_poll_save()? {
                route.step = Step::After;
            }
            return Ok(false);
        }
        Step::After if settled => {
            let Some(readback) = route.capture(commands, "terrain-edit-after.png")? else {
                return Ok(false);
            };
            let before = route.before.as_ref().ok_or("missing before readback")?;
            if before.size != readback.size {
                return Err("window size changed during terrain edit".into());
            }
            let changed = before
                .garden
                .iter()
                .zip(&readback.garden)
                .filter(|(old, new)| old != new)
                .count();
            if (route.expect_hold && changed != 0) || (!route.expect_hold && changed < 100) {
                return Err(format!(
                    "unexpected garden readback change: {changed} pixels"
                ));
            }
            info!(
                "terrain edit after readback {:.3} ms ({changed} garden pixels changed)",
                readback.elapsed.as_secs_f64() * 1000.
            );
            route
                .trace
                .flush()
                .and_then(|()| resources.flush())
                .map_err(|error| error.to_string())?;
            return Ok(true);
        }
        _ => return Ok(false),
    };
    if !changed {
        return Err("editor command did not change the authored terrain".into());
    }
    route.issued += 1;
    Ok(false)
}
