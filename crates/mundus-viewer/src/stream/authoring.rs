use super::{Load, LoadedRoom, PlacementIdentity, Resident, Stream, prepare};
use crate::{ModelSlots, editor::Editor, texture::SubjectBounds, transform};
use bevy::prelude::{AppExit, Commands, MessageWriter, Transform, error};
use mundus_vfs::Vfs;
use mundus_world::{
    AuthoringSceneRequest, BaseGeometry, Bounds, Placement, SpaceScene, WorldIndex,
};
use std::{
    fs::File,
    io::{self, BufWriter, Write},
    path::Path,
    sync::Arc,
};

#[cfg(test)]
mod tests;

pub(super) enum EditorInput {
    Load(AuthoringSceneRequest),
    Resident(Vec<Placement>),
}

impl EditorInput {
    pub(super) fn source(&self) -> &'static str {
        match self {
            Self::Load(_) => "authoring",
            Self::Resident(_) => "resident",
        }
    }

    pub(super) fn prepare(
        self,
        vfs: &Vfs,
        bounds: Bounds,
        index: &WorldIndex,
        slots: &ModelSlots,
        raw_bytes: &mut usize,
    ) -> Result<LoadedRoom, String> {
        match self {
            Self::Load(request) => {
                let loaded = request
                    .load(|key| {
                        let bytes = vfs.read(key)?;
                        *raw_bytes = bytes.len();
                        Ok(bytes)
                    })
                    .map_err(|e| e.to_string())?;
                let room = prepare(metadata(loaded.scene()), bounds, true)?;
                Ok(LoadedRoom::Admission(room, Some(Box::new(loaded))))
            }
            Self::Resident(placements) => {
                let updates = placements
                    .into_iter()
                    .map(|record| {
                        let base = &index.base_objects[slots.bases[&record.base]];
                        let pose = transform(record.pose);
                        let (mesh, bounds) = match &base.geometry {
                            BaseGeometry::Primitive { primitive } => {
                                (false, SubjectBounds::new(pose, *primitive))
                            }
                            BaseGeometry::Mesh { mesh } => (
                                true,
                                SubjectBounds::mesh(pose, index.meshes[slots.meshes[mesh]].bounds),
                            ),
                        };
                        PoseUpdate {
                            record: Arc::new(record),
                            pose,
                            bounds,
                            mesh,
                            textured: base.base_color_texture.is_some(),
                        }
                    })
                    .collect();
                Ok(LoadedRoom::Refresh(updates))
            }
        }
    }
}

pub(super) struct PoseUpdate {
    record: Arc<Placement>,
    pose: Transform,
    bounds: SubjectBounds,
    mesh: bool,
    textured: bool,
}

// These arrays are built in authored placement order. Only poses can change during the session.
pub(super) fn apply_poses(
    room: &mut Resident,
    space: &str,
    updates: Vec<PoseUpdate>,
    commands: &mut Commands,
) {
    let start = room.assets.len() - updates.len();
    let mut meshes = room.placements.iter_mut();
    let mut textures = room.textures.iter_mut();
    let space: Arc<str> = space.into();
    for ((entity, _, _), u) in room.assets[start..].iter().zip(updates) {
        if u.mesh {
            let p = meshes.next().expect("resident mesh placement");
            p.record = u.record.clone();
            p.bounds = u.bounds;
        }
        if u.textured {
            textures.next().expect("resident texture placement").bounds = u.bounds;
        }
        commands.entity(*entity).insert((
            u.pose,
            PlacementIdentity {
                space: space.clone(),
                record: u.record,
            },
        ));
    }
}

// Terrain stays owned by the editable scene. Terrain jobs snapshot only admitted samples.
fn metadata(scene: &SpaceScene) -> SpaceScene {
    SpaceScene {
        terrain: None,
        terrain_pages: scene.terrain.as_ref().map(Into::into),
        placements: scene.placements.clone(),
        sun: scene.sun,
        water_surfaces: scene.water_surfaces.clone(),
        grass_patches: scene.grass_patches.clone(),
        version: scene.version,
        space: scene.space.clone(),
    }
}

pub(super) struct Trace {
    rooms: BufWriter<File>,
    saves: BufWriter<File>,
    save_id: u64,
}

impl Trace {
    pub(super) fn open(dir: &Path) -> io::Result<Self> {
        let mut out = BufWriter::new(File::create(dir.join("authoring_residency.csv"))?);
        writeln!(
            out,
            "event,request,space,revision,source,raw_bytes,worker_terrain_bytes,resident_scenes,resident_terrain_bytes"
        )?;
        let mut saves = BufWriter::new(File::create(dir.join("authoring_save.csv"))?);
        writeln!(saves, "save,event,after_request,key,raw_bytes")?;
        Ok(Self {
            rooms: out,
            saves,
            save_id: 0,
        })
    }

    fn save_event(
        &mut self,
        event: &str,
        request: u32,
        key: &str,
        raw_bytes: Option<usize>,
    ) -> io::Result<()> {
        let bytes = raw_bytes.map(|n| n.to_string()).unwrap_or_default();
        // VFS keys may contain commas or quotes.
        writeln!(
            self.saves,
            "{},{event},{request},\"{}\",{bytes}",
            self.save_id,
            key.replace('"', "\"\"")
        )?;
        self.saves.flush()
    }

    pub(super) fn event(
        &mut self,
        event: &str,
        load: Option<&Load>,
        space: &str,
        work: (usize, usize),
        editor: &Editor,
    ) -> io::Result<()> {
        let (request, revision, source) = load
            .map_or((0, editor.world.scene_revision(space), ""), |l| {
                (l.id, l.author_revision, l.source)
            });
        let (bytes, worker_terrain) = work;
        writeln!(
            self.rooms,
            "{event},{request},{space},{revision},{source},{bytes},{worker_terrain},{},{}",
            editor.world.resident_scene_count(),
            editor.world.resident_terrain_sample_bytes()
        )?;
        self.rooms.flush()
    }
}

impl Stream {
    pub(crate) fn service_save(&mut self, editor: &mut Editor) -> io::Result<()> {
        if !editor.save_queued() || self.inflight.is_some() {
            return Ok(());
        }
        let trace = &mut self.author_trace;
        if let Some(trace) = trace {
            trace.save_id += 1;
            trace.save_event("begin", self.requested, "", None)?;
        }
        let published = editor.finish_save(|key| {
            let result = self.vfs.read(key);
            if let Some(trace) = trace {
                let event = if result.is_ok() { "read" } else { "read_error" };
                trace.save_event(
                    event,
                    self.requested,
                    key,
                    result.as_ref().ok().map(Vec::len),
                )?;
            }
            result
        });
        if let Some(trace) = trace {
            trace.save_event(
                if published { "published" } else { "failed" },
                self.requested,
                "",
                None,
            )?;
        }
        Ok(())
    }

    pub(super) fn note_authoring(
        &mut self,
        event: &str,
        load: Option<&Load>,
        space: &str,
        work: (usize, usize),
        editor: Option<&Editor>,
        exit: &mut MessageWriter<AppExit>,
    ) {
        if let (Some(trace), Some(e)) = (&mut self.author_trace, editor)
            && let Err(err) = trace.event(event, load, space, work, e)
        {
            error!("authoring residency evidence: {err}");
            exit.write(AppExit::error());
        }
    }
}
