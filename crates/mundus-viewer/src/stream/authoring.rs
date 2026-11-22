use super::{Load, LoadedRoom, PlacementIdentity, PreparedPlacements, Resident, Stream, prepare};
use crate::{ModelSlots, editor::Editor, transform};
use bevy::prelude::{AppExit, Commands, MessageWriter, error};
use mundus_vfs::Vfs;
use mundus_world::{AuthoringSceneRequest, Bounds, Placement, SpaceScene, WorldIndex};
use std::{
    fs::File,
    io::{self, BufWriter, Write},
    path::Path,
    sync::Arc,
};

#[cfg(test)]
pub(super) mod tests;

pub(super) enum EditorInput {
    Load(AuthoringSceneRequest),
    Resident(Vec<Placement>, Option<Arc<crate::rtgi::authored::Context>>),
}

impl EditorInput {
    pub(super) fn source(&self) -> &'static str {
        match self {
            Self::Load(_) => "authoring",
            Self::Resident(..) => "resident",
        }
    }

    pub(super) fn prepare(
        self,
        vfs: &Vfs,
        bounds: Bounds,
        index: &WorldIndex,
        slots: &ModelSlots,
        raw_bytes: &mut usize,
        budget: Option<&crate::rtgi::environment::EnvironmentBudget>,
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
                let scene = loaded.scene();
                let mut room = prepare(metadata(scene), bounds, true, index, slots)?;
                room.placements.ray = budget.and_then(|budget| {
                    let context = crate::rtgi::authored::Context::reserve(
                        budget,
                        scene.placements.len(),
                        scene,
                        bounds,
                    );
                    if context.is_none() {
                        bevy::log::warn!(
                            "ray_irradiance editor_fallback space={} reason=editor_metadata_budget",
                            scene.space
                        );
                    }
                    room.placements.ray_manifest(context?, slots)
                });
                Ok(LoadedRoom::Admission(room, Some(Box::new(loaded))))
            }
            Self::Resident(placements, previous) => {
                let mut prepared = PreparedPlacements::new(placements, index, slots, true)?;
                prepared.ray = previous.and_then(|context| prepared.ray_manifest(context, slots));
                Ok(LoadedRoom::Refresh(prepared))
            }
        }
    }
}

impl PreparedPlacements {
    fn ray_manifest(
        &self,
        context: Arc<crate::rtgi::authored::Context>,
        slots: &ModelSlots,
    ) -> Option<Arc<crate::rtgi::authored::Manifest>> {
        use crate::rtgi::authored::{Manifest, Placed};
        if self.records.len() != context.count {
            return None;
        }
        let placements = self
            .records
            .iter()
            .enumerate()
            .map(|(ordinal, p)| {
                let [lo, hi] = self.index.subject(ordinal).bounds.world_bounds();
                let bounds = Bounds {
                    min: lo.to_array(),
                    max: hi.to_array(),
                };
                Placed {
                    base: slots.bases[&p.base],
                    pose: p.pose,
                    bounds: Some(bounds),
                }
            })
            .collect();
        Some(Arc::new(Manifest {
            placements,
            context,
        }))
    }
}

// Only poses can change in the current authoring model. Keep the live root,
// draw bindings and terrain leases, and publish the matching index in this Update.
pub(super) fn apply_poses(
    room: &mut Resident,
    space: &str,
    updates: PreparedPlacements,
    commands: &mut Commands,
) {
    let room = &mut room.placements;
    // Authoring rooms publish one direct draw per ordinal after their non-placement draws.
    debug_assert!(room.static_draws.counts.is_empty());
    let start = room.assets.len() - updates.records.len();
    let mut meshes = room.mesh_placements.iter_mut();
    let mut skinned_bounds = updates.skinned_bounds.into_iter().peekable();
    let space: Arc<str> = space.into();
    for (ordinal, ((entity, _, _), record)) in
        room.assets[start..].iter().zip(updates.records).enumerate()
    {
        let mut draw = commands.entity(*entity);
        let pose = if let Some((_, bounds)) = skinned_bounds.next_if(|(i, _)| *i == ordinal) {
            draw.insert(bounds);
            crate::skin::placed_transform(record.pose)
        } else {
            transform(record.pose)
        };
        let record = Arc::new(record);
        if updates.index.subject(ordinal).mesh.is_some() {
            meshes.next().expect("resident mesh placement").record = record.clone();
        }
        draw.insert((
            pose,
            PlacementIdentity {
                space: space.clone(),
                record,
            },
        ));
    }
    room.authored_ray = updates.ray;
    room.index = updates.index;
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
