use super::{
    Load, LoadedRoom, PlacementDraws, PlacementIdentity, Preparation, PreparedPlacements, Stream,
    batches, prepare,
};
use crate::{ModelSlots, editor::Editor, transform};
use bevy::{
    camera::{primitives::Aabb, visibility::NoFrustumCulling},
    math::Affine3A,
    pbr::StaticMeshInstances,
    prelude::{AppExit, Commands, EntityWorldMut, MessageWriter, Vec3, error},
};
use mundus_vfs::Vfs;
use mundus_world::hlod::{HlodLevel, HlodNode, donors::geometry::GroupPlacementBases};
use mundus_world::{AuthoringSceneRequest, NativeWorld, Placement, SpaceScene};
use std::{
    fs::File,
    io::{self, BufWriter, Write},
    path::Path,
    sync::{Arc, Weak},
};

#[cfg(test)]
pub(super) mod tests;

pub(super) enum EditorInput {
    Load(AuthoringSceneRequest, Option<Arc<GroupPlacementBases>>),
    Resident(Vec<Placement>, Option<DrawSnapshot>),
}

// Picking and edits keep authored ordinals even when several placements share a draw.
pub(super) struct DrawLayout {
    direct: Vec<usize>,
    groups: Vec<(batches::BatchGeometry, Vec<usize>)>,
}

impl DrawLayout {
    pub(super) fn new(plan: &batches::BatchPlan) -> Self {
        let mut groups: Vec<_> = plan
            .groups
            .iter()
            .map(|batch| (batch.geometry, Vec::with_capacity(batch.count as usize)))
            .collect();
        let mut direct = Vec::new();
        for (ordinal, batch) in plan.by_ordinal.iter().enumerate() {
            if let Some(batch) = batch {
                groups[*batch].1.push(ordinal);
            } else {
                direct.push(ordinal);
            }
        }
        Self { direct, groups }
    }

    pub(super) fn batch_members(&self, batch: usize) -> &[usize] {
        &self.groups[batch].1
    }
}

pub(super) struct DrawSnapshot {
    layout: Option<Arc<DrawLayout>>,
    poses: Vec<Weak<[Affine3A]>>,
    ray: Option<Arc<crate::rtgi::authored::Context>>,
}

impl PlacementDraws {
    pub(super) fn authoring_snapshot(&self) -> DrawSnapshot {
        DrawSnapshot {
            layout: self.authoring_layout.clone(),
            poses: self.static_draws.poses.clone(),
            ray: self.authored_ray.as_ref().map(|ray| ray.context.clone()),
        }
    }

    pub(super) fn forest_leaf_changed(
        &self,
        records: &[Placement],
        bases: &GroupPlacementBases,
    ) -> bool {
        let leaf = |[x, _, z]: [f32; 3]| HlodNode::from_world_xz(HlodLevel::Cell128, [x, z]).ok();
        self.mesh_placements.iter().any(|previous| {
            previous.record.marker.is_none()
                && bases.contains(&previous.record.base)
                && leaf(previous.record.pose.translation)
                    != leaf(records[previous.ordinal].pose.translation)
        })
    }
}

pub(super) struct PoseRefresh {
    placements: PreparedPlacements,
    batches: Vec<BatchRefresh>,
}

struct BatchRefresh {
    batch: usize,
    instances: StaticMeshInstances,
    bounds: Aabb,
    widths: Vec3,
}

impl DrawSnapshot {
    fn refresh_batches(
        &self,
        placements: &PreparedPlacements,
        world: &NativeWorld,
    ) -> Vec<BatchRefresh> {
        let Some(layout) = &self.layout else {
            return Vec::new();
        };
        layout
            .groups
            .iter()
            .zip(&self.poses)
            .enumerate()
            .filter_map(|(batch, ((geometry, members), previous))| {
                let pose = |subject: usize| {
                    let ordinal = placements.index.placement_ordinal(subject);
                    transform(placements.records[ordinal].pose).compute_affine()
                };
                if previous.upgrade().is_some_and(|previous| {
                    members
                        .iter()
                        .copied()
                        .map(pose)
                        .eq(previous.iter().copied())
                }) {
                    return None;
                }
                let poses: Arc<[_]> = members.iter().copied().map(pose).collect();
                // Rigid authored poses are valid instance transforms. For an extreme
                // coordinate where a tighter group box overflows, keep it conservative.
                let (bounds, widths) = batches::union_bounds(&poses, geometry.local_bounds(world))
                    .unwrap_or_else(|| {
                        let extent = Vec3::splat(f32::MAX);
                        (
                            Aabb {
                                center: Vec3::ZERO.into(),
                                half_extents: extent.into(),
                            },
                            extent,
                        )
                    });
                Some(BatchRefresh {
                    batch,
                    bounds,
                    widths,
                    instances: StaticMeshInstances::new(poses).expect("validated rigid poses"),
                })
            })
            .collect()
    }
}

impl EditorInput {
    pub(super) fn source(&self) -> &'static str {
        match self {
            Self::Load(..) => "authoring",
            Self::Resident(..) => "resident",
        }
    }

    pub(super) fn prepare(
        self,
        vfs: &Vfs,
        space: &mundus_world::Space,
        index: &NativeWorld,
        slots: &ModelSlots,
        raw_bytes: &mut usize,
        budget: Option<&crate::rtgi::environment::EnvironmentBudget>,
    ) -> Result<LoadedRoom, String> {
        match self {
            Self::Load(request, forest) => {
                let loaded = request
                    .load(|key| {
                        let bytes = vfs.read(key)?;
                        *raw_bytes = bytes.len();
                        Ok(bytes)
                    })
                    .map_err(|e| e.to_string())?;
                let scene = loaded.scene();
                let mut room = prepare(
                    metadata(scene, budget.is_some()),
                    space.bounds,
                    true,
                    index,
                    slots,
                )?;
                if budget.is_none() {
                    room.page_source = Some(super::placement_pages::prepare_authoring(
                        scene, space, index, slots, forest,
                    )?);
                }
                room.placements.ray = budget.and_then(|budget| {
                    let context = crate::rtgi::authored::Context::reserve(
                        budget,
                        scene.placements.len(),
                        scene,
                        space.bounds,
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
                let prepared = PreparedPlacements::new(placements, index, slots, true)?;
                Ok(LoadedRoom::Refresh(PoseRefresh::new(
                    prepared, previous, index, slots,
                )))
            }
        }
    }
}

impl PoseRefresh {
    pub(super) fn direct_surface_bases(
        &self,
        slots: &ModelSlots,
    ) -> super::records_materials::DirectSurfaceBases {
        super::records_materials::DirectSurfaceBases::collect(&self.placements.records, slots)
    }

    pub(super) fn new(
        mut placements: PreparedPlacements,
        previous: Option<DrawSnapshot>,
        world: &NativeWorld,
        slots: &ModelSlots,
    ) -> Self {
        let batches = previous.as_ref().map_or_else(Vec::new, |snapshot| {
            snapshot.refresh_batches(&placements, world)
        });
        placements.ray =
            previous.and_then(|snapshot| placements.ray_manifest(snapshot.ray?, slots));
        Self {
            placements,
            batches,
        }
    }
}

impl PreparedPlacements {
    fn ray_manifest(
        &self,
        context: Arc<crate::rtgi::authored::Context>,
        slots: &ModelSlots,
    ) -> Option<Arc<crate::rtgi::authored::Manifest>> {
        use crate::rtgi::authored::Manifest;
        if self.records.len() != context.count {
            return None;
        }
        Some(Arc::new(Manifest {
            placements: self.ray_placements(slots),
            context,
        }))
    }
}

// Pose refresh keeps the live root, draw bindings and terrain leases.
// Sun edits are applied independently to the existing light in this Update.
pub(super) fn apply_poses(
    room: &mut PlacementDraws,
    preparation: &mut Preparation,
    space: &str,
    refresh: PoseRefresh,
    commands: &mut Commands,
) {
    let warm_edited_batches = !refresh.batches.is_empty()
        && match *preparation {
            Preparation::Unassigned => false,
            Preparation::AwaitExtraction(view)
            | Preparation::Checking(view)
            | Preparation::Ready(view) => preparation.assign(view, true),
        };
    let PoseRefresh {
        placements: updates,
        batches,
    } = refresh;
    if !batches.is_empty() {
        room.mesh_binding_revision += 1;
    }
    for update in batches {
        let draw = room.static_draws.start + update.batch;
        let entity = room.assets[draw].0;
        if let Some(lod_draw) = room.material_lod_draws.get_mut(&draw) {
            lod_draw.update_batch(
                update.bounds,
                update.widths,
                room.static_draws.counts[update.batch],
            );
        }
        room.static_draws.poses[update.batch] = update.instances.pose_lifetime();
        if let Some(scale) = room.static_draws.planar_scales.get_mut(update.batch) {
            *scale = update.instances.max_scale();
        }
        if let Some(lod) = room.static_draws.lod_mut(draw) {
            lod.update_bounds(update.bounds, update.widths);
            if lod.main_detail.take().is_some() {
                commands
                    .entity(entity)
                    .remove::<bevy::pbr::MainViewMeshLod>();
            }
            let slot = room.static_draws.mesh_slots[update.batch].expect("spatial mesh batch");
            let group = room
                .mesh_groups
                .get_mut(&slot)
                .expect("published mesh group");
            group.view_revision = None;
            group.main_view_revision = None;
            group.available_meshes = [None; 3];
            group.retained_mesh = None;
        }
        commands
            .entity(entity)
            .queue(move |mut draw: EntityWorldMut| {
                let mut instances = draw
                    .get_mut::<StaticMeshInstances>()
                    .expect("current static authoring draw");
                assert!(instances.replace_transforms(update.instances));
                draw.insert(update.bounds);
                if warm_edited_batches {
                    draw.insert(NoFrustumCulling);
                }
            });
    }
    let direct_start = room.static_draws.start + room.static_draws.counts.len();
    let mut direct = room.assets[direct_start..].iter();
    let mut ordinals = room
        .authoring_layout
        .as_ref()
        .map(|layout| layout.direct.iter().copied().peekable());
    let mut meshes = room.mesh_placements.iter_mut().peekable();
    let mut skinned_bounds = updates.skinned_bounds.into_iter().peekable();
    let space: Arc<str> = space.into();
    for (placement_ordinal, record) in updates.records.into_iter().enumerate() {
        let current_pose = record.pose;
        let mut next_record = Some(record);
        let mut identity = None;
        for ordinal in updates.index.draw_range(placement_ordinal) {
            let mesh = meshes.next_if(|placement| placement.subject == ordinal);
            let is_direct = ordinals
                .as_mut()
                .is_none_or(|ordinals| ordinals.next_if_eq(&ordinal).is_some());
            let entity = is_direct.then(|| direct.next().expect("authoring draw").0);
            if mesh
                .as_ref()
                .is_some_and(|mesh| mesh.record.pose == current_pose)
            {
                // Consume the parallel skinned-bounds entry even for an unchanged pose.
                skinned_bounds.next_if(|(i, _)| *i == ordinal);
                continue;
            }
            let record = Arc::clone(identity.get_or_insert_with(|| {
                Arc::new(next_record.take().expect("retain the authored record once"))
            }));
            if let Some(mesh) = mesh {
                mesh.record = record.clone();
            }
            let Some(entity) = entity else { continue };
            let mut draw = commands.entity(entity);
            let pose = if let Some((_, bounds)) = skinned_bounds.next_if(|(i, _)| *i == ordinal) {
                draw.insert(bounds);
                crate::skin::placed_transform(record.pose)
            } else {
                transform(record.pose)
            };
            draw.insert((
                pose,
                PlacementIdentity {
                    space: space.clone(),
                    record,
                },
            ));
        }
    }
    room.ray_watch.invalidate();
    room.authored_ray = updates.ray;
    room.index = updates.index;
    room.projection_revision += 1;
}

// Terrain stays owned by the editable scene. Terrain jobs snapshot only admitted samples.
fn metadata(scene: &SpaceScene, include_placements: bool) -> SpaceScene {
    SpaceScene {
        terrain: None,
        terrain_pages: scene.terrain.as_ref().map(Into::into),
        placements: if include_placements {
            scene.placements.clone()
        } else {
            Vec::new()
        },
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
