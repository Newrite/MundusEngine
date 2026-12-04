//! Native editor regression. All scene mutations go through the normal command and stream systems.
mod cut;
use super::{Published, Runtime, authored};
use crate::{
    Pilot, SceneIndex,
    editor::Editor,
    render::{
        MainEye,
        viewport_depth::{self, HdrPhases, ViewportDepth},
    },
    stream::{PlacementIdentity, Stream},
};
use bevy::{app::AppExit, ecs::system::SystemParam, prelude::*, render::RenderApp};
use mundus_vfs::{Mount, Vfs};
use mundus_world::{Pose, USER_LAYER_KEY, WorldEditor};
use std::{
    error::Error,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

const WALL: &str = "wall";
const AWAY: &str = "holding";
const DONOR: &str = "offscreen-wall";
const ORIGINAL: [f32; 3] = [25.25, 4., 8.5];
const MOVED: [f32; 3] = [6., 4., 8.5];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Baseline,
    Moved,
    Undone,
    Redone,
    Save,
    Away,
    Turned,
    Reopened,
}

#[derive(Resource)]
pub(crate) struct Route {
    base: Arc<Vfs>,
    user: PathBuf,
    pack: PathBuf,
    stage: Stage,
    previous: Option<u64>,
    pending: Option<u64>,
    started: Instant,
}

pub(crate) fn install(
    app: &mut App,
    directory: PathBuf,
    user: Option<&Path>,
    base: Arc<Vfs>,
) -> Result<(), Box<dyn Error>> {
    let user = user.ok_or("--ray-editor-route requires --editor")?;
    let cut = app.world().resource::<SceneIndex>().0.id == "rtgi-wall-editor-cut";
    if !cut && app.world().resource::<SceneIndex>().0.id != "rtgi-wall-editor" {
        return Err("--ray-editor-route requires the prepared wall editor fixture".into());
    }
    let settings = app
        .world()
        .get_resource::<Runtime>()
        .and_then(|rt| rt.settings.receiver)
        .ok_or("--ray-editor-route requires the HDR wall receiver configuration")?;
    let count = settings
        .hdr_capture_phase_count
        .filter(|n| n.get() == 8)
        .ok_or("--ray-editor-route requires eight registered phases")?;
    let pack = directory.join("saved-layer-pack");
    if pack.exists() || user.read_dir()?.next().transpose()?.is_some() {
        return Err("--ray-editor-route requires a fresh user layer and output pack".into());
    }
    let phases = HdrPhases::new(count);
    viewport_depth::install(app);
    app.sub_app_mut(RenderApp).insert_resource(phases.clone());
    if cut {
        cut::install(app);
    }
    app.insert_resource(phases)
        .insert_resource(Route {
            base,
            user: user.into(),
            pack,
            stage: Stage::Baseline,
            previous: None,
            pending: None,
            started: Instant::now(),
        })
        .add_systems(Update, record.after(crate::route::record));
    Ok(())
}

#[derive(SystemParam)]
struct Observation<'w, 's> {
    editor: ResMut<'w, Editor>,
    index: ResMut<'w, SceneIndex>,
    pilot: ResMut<'w, Pilot>,
    stream: ResMut<'w, Stream>,
    rt: Res<'w, Runtime>,
    published: Res<'w, Published>,
    authored: Res<'w, authored::State>,
    phases: Res<'w, HdrPhases>,
    frame: Res<'w, bevy::diagnostic::FrameCount>,
    cut: Option<ResMut<'w, cut::Window>>,
    depth: ResMut<'w, ViewportDepth>,
    eye: Query<'w, 's, Entity, With<MainEye>>,
    placements: Query<'w, 's, (&'static PlacementIdentity, &'static Transform)>,
}

fn record(mut route: ResMut<Route>, mut scene: Observation, mut exit: MessageWriter<AppExit>) {
    match route.step(&mut scene) {
        Ok(true) => {
            exit.write(AppExit::Success);
        }
        Ok(false) => {}
        Err(e) => {
            error!("ray editor regression failed at {:?}: {e}", route.stage);
            exit.write(AppExit::error());
        }
    }
}

impl Route {
    fn step(&mut self, s: &mut Observation) -> Result<bool, Box<dyn Error>> {
        if self.started.elapsed() > Duration::from_secs(90) {
            return Err(
                "timed out waiting for an editor generation or its eight pixel pairs".into(),
            );
        }
        match self.stage {
            Stage::Save => {
                if s.editor.request_or_poll_save()? {
                    info!("ray_editor saved generation={:?}", self.previous);
                    s.pilot.space = AWAY.into();
                    if s.cut.is_some() {
                        s.pilot.pose = Pose {
                            translation: [13.5, 3., 4.],
                            rotation: [0., 1., 0., 0.],
                        };
                        s.pilot.crossings += 1;
                        self.stage = Stage::Turned;
                        self.mark(s, "Turned")?;
                    } else {
                        self.stage = Stage::Away;
                    }
                }
                return Ok(false);
            }
            Stage::Away => {
                if !s.stream.ready(AWAY)
                    || s.stream.resident_names().any(|x| x == WALL)
                    || s.editor.world.scene(WALL).is_some()
                {
                    return Ok(false);
                }
                if !s.published.rejected(self.previous.unwrap())
                    || s.published.bound_generation().is_some()
                {
                    return Err("departed wall still publishes irradiance".into());
                }
                self.reopen(s)?;
                return Ok(false);
            }
            _ => {}
        }
        if let Some(previous) = self.previous
            && (!s.published.rejected(previous) || s.published.bound_generation() == Some(previous))
        {
            return Err(format!("previous field {previous} survived {:?}", self.stage).into());
        }
        let Some(generation) = s.published.bound_generation() else {
            return Ok(false);
        };
        let Some(volume) = &s.published.volume else {
            return Ok(false);
        };
        let Some(input) = &s.authored.ready else {
            return Ok(false);
        };
        let space = if self.stage == Stage::Turned {
            AWAY
        } else {
            WALL
        };
        let Some((root, manifest)) = s.stream.authored_ray_scene(space) else {
            return Ok(false);
        };
        if volume.owner.space != space
            || volume.owner.exterior_revision != s.authored.serial
            || volume.owner.revision != s.stream.room_revision(space)
            || !Arc::ptr_eq(manifest, &input.manifest)
        {
            return Err("bound field does not own the current editor manifest".into());
        }
        if let Some(result) = s.depth.take_result()
            && self.pending == Some(result.id)
        {
            self.pending = None;
        }
        if !s.phases.ready(generation) {
            if self.pending.is_none() {
                self.pending = Some(s.rt.settings.receiver.unwrap().request_pixel(
                    &mut s.depth,
                    s.eye.single()?,
                    None,
                ));
            }
            return Ok(false);
        }
        let room = s
            .editor
            .world
            .scene(space)
            .ok_or("current editor room missing")?;
        let donor = room
            .placements
            .iter()
            .find(|p| p.id == DONOR)
            .ok_or("current donor missing")?;
        let expected = if self.stage == Stage::Turned {
            [6.75, 4., 7.5]
        } else if matches!(self.stage, Stage::Baseline | Stage::Undone) {
            ORIGINAL
        } else {
            MOVED
        };
        let matches_raster = s.placements.iter().any(|(id, t)| {
            &*id.space == space && id.record.id == DONOR && t.translation.to_array() == expected
        });
        if donor.pose.translation != expected || !matches_raster {
            return Err("saved donor pose and raster draw disagree".into());
        }
        info!(
            "ray_editor sample stage={:?} generation={generation} source_generation={} room_revision={} editor_revision={} root={root:?} donor={expected:?} field_min={:?} field_max={:?} space={space}",
            self.stage,
            s.authored.serial,
            volume.owner.revision,
            s.editor.world.scene_revision(space),
            input.region.field.min,
            input.region.field.max
        );
        let pose = donor.pose;
        self.previous = Some(generation);
        self.pending = None;
        s.depth.clear();
        self.stage = match self.stage {
            Stage::Baseline => {
                let change = s.editor.world.set_placement_pose(
                    WALL,
                    DONOR,
                    Pose {
                        translation: MOVED,
                        ..pose
                    },
                );
                if !s.editor.feedback(change, &mut s.index, &mut s.stream) {
                    return Err("editor move failed".into());
                }
                Stage::Moved
            }
            Stage::Moved => {
                if !s.editor.undo(&mut s.index, &mut s.stream) {
                    return Err("editor undo failed".into());
                }
                Stage::Undone
            }
            Stage::Undone => {
                if !s.editor.redo(&mut s.index, &mut s.stream) {
                    return Err("editor redo failed".into());
                }
                Stage::Redone
            }
            Stage::Redone => Stage::Save,
            Stage::Turned => {
                self.reopen(s)?;
                return Ok(false);
            }
            Stage::Reopened => return Ok(true),
            _ => unreachable!(),
        };
        match self.stage {
            Stage::Moved => self.mark(s, "Moved")?,
            Stage::Undone => self.mark(s, "Undone")?,
            Stage::Redone => self.mark(s, "Redone")?,
            _ => {}
        }
        Ok(false)
    }

    fn mark(&mut self, s: &mut Observation, stage: &'static str) -> Result<(), Box<dyn Error>> {
        if let Some(cut) = s.cut.as_deref_mut() {
            cut.start(
                stage,
                self.previous.unwrap(),
                s.eye.single()?,
                &s.pilot,
                &s.phases,
                s.frame.0,
            );
            // Register one request at the mutation. Encoding waits for the
            // actual new published image and physical view binding; a cold or
            // retired generation performs no copy or map.
            self.pending = Some(s.rt.settings.receiver.unwrap().request_pixel(
                &mut s.depth,
                s.eye.single()?,
                self.previous,
            ));
        }
        Ok(())
    }

    fn reopen(&mut self, s: &mut Observation) -> Result<(), Box<dyn Error>> {
        if s.stream.resident_names().any(|x| x == WALL) || s.editor.world.scene(WALL).is_some() {
            return Err("wall was not evicted before packed reopen".into());
        }
        // A fresh editor reads the saved commands only from the newly published pack.
        let loose = Vfs::new(vec![Mount::loose(&self.user)?]);
        let stats = mundus_vfs::publish(&loose, &self.pack)?;
        let packed = Vfs::new(vec![Mount::packed(&self.pack)?]);
        if packed.read(USER_LAYER_KEY)? != loose.read(USER_LAYER_KEY)? {
            return Err("packed layer differs".into());
        }
        let reopened = WorldEditor::open_index_with_catalog(
            |key| {
                if key == USER_LAYER_KEY {
                    packed.read(key)
                } else {
                    self.base.read(key)
                }
            },
            |_| Ok(s.index.0.catalog().clone()),
        )?;
        *s.index = SceneIndex::new(reopened.index().clone());
        *s.editor = Editor::new(reopened, self.user.clone());
        s.pilot.space = WALL.into();
        if s.cut.is_some() {
            s.pilot.pose = s.index.0.spawn.pose;
            s.pilot.crossings += 1;
        }
        self.stage = Stage::Reopened;
        self.mark(s, "Reopened")?;
        info!(
            "ray_editor reopened packed_entries={} evicted_generation={:?}",
            stats.written_entries, self.previous
        );
        Ok(())
    }
}
