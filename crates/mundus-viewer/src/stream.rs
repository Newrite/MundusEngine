use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io,
    num::NonZeroU32,
    sync::{Arc, Weak},
    time::Duration,
};

use crate::environment::{self, WaterFlow, WaterNormals};
use crate::texture::SubjectBounds;
mod demand;
use crate::{
    Pilot, SceneIndex,
    config::{DEFAULT_STATIC_MESH_BATCH_CELL_METERS, ExteriorView},
    editor::Editor,
    geometry::{MeshStream, Tier},
    portal,
    render::Surface,
    transform,
};
use bevy::{
    app::AppExit,
    asset::{StrongHandle, UntypedAssetId},
    camera::visibility::{NoAutoAabb, NoFrustumCulling, RenderLayers},
    ecs::system::SystemParam,
    light::NotShadowCaster,
    pbr::{
        ExtractedDirectionalLight, PendingShadowQueues, PreparedMaterial, Shadow,
        SpecializedMaterialPipelineCache, StaticLodOutcome, StaticLodReceipt, StaticLodTicket,
        StaticMeshInstanceBuffers, StaticMeshInstances, StaticMeshLodRequests,
    },
    prelude::*,
    render::{
        MainWorld,
        batching::NoAutomaticBatching,
        erased_render_asset::ErasedRenderAssets,
        mesh::RenderMesh,
        render_asset::RenderAssets,
        render_phase::ViewBinnedRenderPhases,
        render_resource::{CachedPipelineState, CachedRenderPipelineId, PipelineCache},
        renderer::RenderDevice,
        sync_world::MainEntity,
        view::RetainedViewEntity,
    },
    shader::ShaderCacheError,
    tasks::{IoTaskPool, Task, block_on, poll_once},
    window::PrimaryWindow,
};
pub(crate) use demand::{PlacementDemand, update_placement_demand};
use mundus_vfs::Vfs;
use mundus_world::{
    BaseAlpha, BaseGeometry, LoadedAuthoringScene, Placement, Primitive, SpaceScene, Sun,
};
use spatial::{PlacementHit, PlacementIndex, PlacementSubject};

mod authoring;
mod batches;
mod draw_lod;
mod spatial;
use draw_lod::{DrawLodTrace, SpatialDraw};

pub const ROOM_LAYERS: [usize; 2] = [1, 2];
type TerrainChanges = (
    u64,
    BTreeSet<[u32; 2]>,
    Vec<mundus_world::TerrainSampleChange>,
);

struct Object {
    mesh: Mesh,
    material: StandardMaterial,
    water: Option<WaterFlow>,
    transform: Transform,
}

struct PreparedPlacements {
    records: Vec<Placement>,
    index: PlacementIndex,
    pose_bytes: u128,
    /// Only weighted direct draws need translation-dependent local bounds.
    skinned_bounds: Vec<(usize, bevy::camera::primitives::Aabb)>,
}

impl PreparedPlacements {
    fn new(
        records: Vec<Placement>,
        world: &mundus_world::WorldIndex,
        slots: &crate::ModelSlots,
        editor: bool,
    ) -> Result<Self, String> {
        #[cfg(feature = "tracy")]
        let _zone = info_span!("streaming.worker.placement_index").entered();
        let mut pose_bytes = 0u128;
        let mut skinned_bounds = Vec::new();
        let subjects = records
            .iter()
            .enumerate()
            .map(|(ordinal, p)| {
                let base = &world.base_objects[slots.bases[&p.base]];
                let pose = transform(p.pose);
                let (bounds, mesh) = match &base.geometry {
                    BaseGeometry::Primitive { primitive } => {
                        (SubjectBounds::new(pose, *primitive), None)
                    }
                    BaseGeometry::Mesh { mesh } => {
                        let slot = slots.meshes[mesh];
                        let asset = &world.meshes[slot];
                        let bounds = if let Some(layout) = asset.skin {
                            pose_bytes += u128::from(crate::skin::pose_bytes(layout.joint_count));
                            let local = asset
                                .local_bounds_at(p.pose)
                                .map_err(|e| format!("placement {}: {e}", p.id))?;
                            skinned_bounds.push((ordinal, crate::skin::aabb(local)));
                            SubjectBounds::authored_mesh(
                                crate::skin::placed_transform(p.pose),
                                local,
                            )
                        } else if editor {
                            SubjectBounds::authored_mesh(pose, asset.bounds)
                        } else {
                            SubjectBounds::mesh(pose, asset.bounds)
                        };
                        (bounds, Some(slot))
                    }
                };
                Ok(PlacementSubject {
                    bounds,
                    texture: base
                        .base_color_texture
                        .as_ref()
                        .map(|id| slots.textures[id]),
                    mesh,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        Ok(Self {
            records,
            pose_bytes,
            skinned_bounds,
            index: if editor {
                PlacementIndex::authoring(subjects)
            } else {
                PlacementIndex::new(subjects)
            },
        })
    }
}

struct PreparedRoom {
    static_batches: batches::BatchPlan,
    placements: PreparedPlacements,
    objects: Vec<Object>,
    sun: Option<Sun>,
    water_count: usize,
    grass_patch_count: usize,
    terrain: Option<Arc<crate::terrain::PageSource>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct RoomView {
    camera: Entity,
    shadows: bool,
}

#[derive(Clone, Copy, Default)]
enum Preparation {
    #[default]
    Unassigned,
    AwaitExtraction(RoomView),
    Checking(RoomView),
    Ready(RoomView),
}

impl Preparation {
    fn assign(&mut self, view: RoomView, reactivated: bool) -> bool {
        if let Self::AwaitExtraction(old) | Self::Checking(old) | Self::Ready(old) = *self
            && old == view
            && !reactivated
        {
            return false;
        }
        *self = Self::AwaitExtraction(view);
        true
    }

    fn check(&mut self) -> Option<RoomView> {
        match *self {
            // ExtractSchedule sees the pipelines queued by the previous render.
            // Wait for this assignment to run through extraction and queuing.
            Self::AwaitExtraction(view) => {
                *self = Self::Checking(view);
                None
            }
            Self::Checking(view) => Some(view),
            _ => None,
        }
    }

    fn ready(self) -> bool {
        matches!(self, Self::Ready(_))
    }

    fn shadows(self) -> bool {
        match self {
            Self::Unassigned => false,
            Self::AwaitExtraction(view) | Self::Checking(view) | Self::Ready(view) => view.shadows,
        }
    }
}

type DrawAsset = (Entity, Option<AssetId<Mesh>>, AssetId<StandardMaterial>);
type TerrainDrawAsset = (Entity, Option<AssetId<Mesh>>, UntypedAssetId);

struct Resident {
    pose_bytes: u64,
    static_draws: StaticDraws,
    terrain: Option<Arc<crate::terrain::PageSource>>,
    terrain_draws: BTreeMap<Entity, TerrainDrawAsset>,
    coverage_ready: bool,
    sun: Option<Entity>,
    index: PlacementIndex,
    texture_bindings: Vec<TextureBinding>,
    texture_slots: Vec<usize>,
    mesh_groups: BTreeMap<usize, MeshGroup>,
    root: Entity,
    // Keep joint dirtiness out of the static placement and terrain tree.
    skinned_root: Option<Entity>,
    layer: usize,
    revision: u64,
    requested_revision: u64,
    assets: Vec<DrawAsset>,
    placements: Vec<MeshPlacement>,
    preparation: Preparation,
}

#[derive(Default)]
struct StaticDraws {
    // The grouped entities occupy a contiguous slice of the room's physical draws.
    start: usize,
    counts: Vec<u32>,
    lods: Vec<Option<SpatialDraw>>,
    reserved_bytes: u64,
}

impl StaticDraws {
    fn lod(&self, draw: usize) -> Option<&SpatialDraw> {
        self.lods.get(draw.checked_sub(self.start)?)?.as_ref()
    }
    fn lod_mut(&mut self, draw: usize) -> Option<&mut SpatialDraw> {
        self.lods.get_mut(draw.checked_sub(self.start)?)?.as_mut()
    }
}

impl Resident {
    fn log_batches(&self, event: &str, space: &str) {
        info!(
            "static_mesh_batches event={event} space={space} batches={} instances={} mesh_draws={} mesh_placements={} reserved_bytes={}",
            self.static_draws.counts.len(),
            self.static_draws
                .counts
                .iter()
                .copied()
                .map(u64::from)
                .sum::<u64>(),
            self.mesh_groups
                .values()
                .map(|g| g.draws.len())
                .sum::<usize>(),
            self.placements.len(),
            self.static_draws.reserved_bytes,
        );
    }

    fn covered(&self) -> bool {
        self.terrain.is_none() || self.coverage_ready
    }
    fn ready_view(&self) -> Option<RoomView> {
        match self.preparation {
            Preparation::Ready(view)
                if self.covered() && self.revision == self.requested_revision =>
            {
                Some(view)
            }
            _ => None,
        }
    }

    fn draws(&self) -> impl Iterator<Item = TerrainDrawAsset> + '_ {
        self.assets
            .iter()
            .map(|&(entity, mesh, material)| (entity, mesh, material.untyped()))
            .chain(self.terrain_draws.values().copied())
    }
}

struct TextureBinding {
    slot: usize,
    material: AssetId<StandardMaterial>,
    ordinal: usize,
}

#[derive(Default)]
struct MeshGroup {
    draws: Vec<usize>,
    // Spatial rigid batches occupy the prefix. Remaining draws share the active handle.
    spatial_count: usize,
    revisit: Vec<usize>,
    ordinary: HashMap<usize, AssetId<Mesh>>,
    view_revision: Option<(u64, bool)>,
    available_meshes: [Option<AssetId<Mesh>>; 3],
    // Placements using the shared handle. Each spatial batch owns its member list.
    members: Vec<usize>,
    bound: Option<AssetId<Mesh>>,
    /// Only skinned direct groups have a cursor. Joints are installed once.
    installed_skins: Option<usize>,
}

struct LodTicket {
    sequence: u64,
    promoted_from: Option<(u64, Tier)>,
    urgent: bool,
    token: Option<StaticLodTicket>,
    draw: RequestedDraw,
}

#[derive(Clone)]
struct RequestedDraw {
    space: Arc<str>,
    root: Entity,
    draw: usize,
    slot: usize,
    tier: Tier,
}

struct RetiringSkins {
    bytes: u64,
    draws: Vec<Entity>,
}

struct HeldSkins {
    bytes: u128,
    revision: u64,
    author_revision: u64,
}

pub(crate) struct BoundPlacement<'a> {
    pub record: &'a Placement,
    pub entity: Entity,
    pub mesh: AssetId<Mesh>,
    pub material: AssetId<StandardMaterial>,
    pub member: Option<usize>,
    pub lod_pixels: Option<u32>,
}

struct MeshPlacement {
    record: Arc<Placement>,
    ordinal: usize,
    draw: usize,
}

/// Authored identity survives visual handle swaps and is recovered from
/// the same records after a room unload, edit, or process restart.
#[derive(Component)]
pub struct PlacementIdentity {
    pub space: Arc<str>,
    pub record: Arc<Placement>,
}

struct Load {
    id: u64,
    space: String,
    revision: u64,
    author_revision: u64,
    source: &'static str,
    cancelled: bool,
    task: Task<LoadResult>,
}

struct LoadResult {
    raw_bytes: usize,
    result: Result<LoadedRoom, String>,
}

enum LoadedRoom {
    Admission(PreparedRoom, Option<Box<LoadedAuthoringScene>>),
    Refresh(PreparedPlacements),
}

#[derive(Resource)]
pub struct Stream {
    author_trace: Option<authoring::Trace>,
    vfs: Arc<Vfs>,
    delay: Duration,
    inflight: Option<Load>,
    resident: BTreeMap<String, Resident>,
    pub(crate) static_mesh_batch_gpu_bytes: u64,
    pub(crate) static_mesh_batch_cell_meters: NonZeroU32,
    pub(crate) static_mesh_batch_spatial_lod: bool,
    draw_lod_trace: Option<DrawLodTrace>,
    lod_tickets: HashMap<Entity, LodTicket>,
    lod_retirement_revision: u64,
    pub(crate) skin_settings: crate::config::SkinSettings,
    pub(crate) skin_seconds: f64,
    pub(crate) terrain_clumps: bool,
    pub(crate) tuft_templates: Option<Arc<crate::terrain::compact::Templates>>,
    pub(crate) terrain_blade_fade: Option<([f32; 2], f32)>,
    held_skins: HashMap<String, HeldSkins>,
    retiring_skins: Vec<RetiringSkins>,
    /// Changes when the placement inputs visible to demand are published or removed.
    placement_revision: u64,
    failed: HashMap<String, u64>,
    edit_epoch: u64,
    pub(crate) terrain_changes: BTreeMap<String, TerrainChanges>,
    pub revision: u64,
    pub aperture_ready: bool,
    pub discarded: u32,
    pub requested: u32,
}

/// The published room and camera ownership used to interpret a pick ray.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PlacementPickContext {
    root: Entity,
    revision: u64,
    camera: Entity,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct StartupMeshCoverage {
    pub ready: bool,
    pub room_ready: bool,
    pub required: usize,
    pub confirmed: usize,
    pub slots: Vec<crate::geometry::StartupMeshSlot>,
}

impl Stream {
    pub(crate) fn has_static_mesh_draw(&self, space: &str, slot: usize) -> bool {
        self.resident.get(space).is_some_and(|room| {
            let batch =
                room.static_draws.start..room.static_draws.start + room.static_draws.counts.len();
            room.mesh_groups
                .get(&slot)
                .and_then(|g| g.draws.first())
                .is_some_and(|draw| batch.contains(draw))
        })
    }

    pub(crate) fn exterior_sun(&self, space: &str) -> Option<Entity> {
        let resident = self.resident.get(space)?;
        resident.terrain.as_ref()?;
        resident.sun
    }

    pub fn new(vfs: Arc<Vfs>, delay: Duration) -> Self {
        Self {
            author_trace: None,
            vfs,
            delay,
            inflight: None,
            resident: BTreeMap::new(),
            static_mesh_batch_gpu_bytes: 0,
            static_mesh_batch_cell_meters: DEFAULT_STATIC_MESH_BATCH_CELL_METERS,
            static_mesh_batch_spatial_lod: false,
            draw_lod_trace: None,
            lod_tickets: default(),
            lod_retirement_revision: 0,
            skin_settings: default(),
            skin_seconds: 0.0,
            terrain_clumps: false,
            tuft_templates: None,
            terrain_blade_fade: None,
            held_skins: default(),
            retiring_skins: default(),
            placement_revision: 0,
            failed: HashMap::new(),
            edit_epoch: 0,
            terrain_changes: BTreeMap::new(),
            revision: 0,
            aperture_ready: false,
            discarded: 0,
            requested: 0,
        }
    }
    pub fn trace_authoring(&mut self, dir: &std::path::Path, editor: &Editor) -> io::Result<()> {
        let mut trace = authoring::Trace::open(dir)?;
        trace.event("open", None, "", (0, 0), editor)?;
        self.author_trace = Some(trace);
        Ok(())
    }

    pub(crate) fn trace_draw_lods(&mut self, dir: &std::path::Path) -> io::Result<()> {
        self.draw_lod_trace = Some(DrawLodTrace::new(dir)?);
        Ok(())
    }

    pub fn placement_changed(&mut self, space: &str) {
        if let Some(room) = self.resident.get_mut(space) {
            self.revision += 1;
            room.requested_revision = self.revision;
        }
    }

    pub(crate) fn room_revision(&self, space: &str) -> u64 {
        self.resident.get(space).map_or(0, |r| r.requested_revision)
    }

    pub fn terrain_changed(
        &mut self,
        space: String,
        pages: BTreeSet<[u32; 2]>,
        samples: Vec<mundus_world::TerrainSampleChange>,
    ) {
        self.edit_epoch += 1;
        let (epoch, dirty, changes) = self.terrain_changes.entry(space).or_default();
        *epoch = self.edit_epoch;
        dirty.extend(pages);
        changes.extend(samples);
    }

    pub fn ready(&self, space: &str) -> bool {
        self.aperture_ready
            && self
                .resident
                .get(space)
                .and_then(Resident::ready_view)
                .is_some()
    }

    pub(crate) fn placement_pick_context(
        &self,
        space: &str,
        main_camera: Entity,
    ) -> Option<PlacementPickContext> {
        let room = self.resident.get(space)?;
        if !self.aperture_ready || !room.index.is_pickable() {
            return None;
        }
        (room.ready_view()?.camera == main_camera).then_some(PlacementPickContext {
            root: room.root,
            revision: room.revision,
            camera: main_camera,
        })
    }

    pub(crate) fn pick_placement_hit(
        &self,
        space: &str,
        context: PlacementPickContext,
        ray: Ray3d,
        max_distance: f32,
    ) -> Option<PlacementHit> {
        if self.placement_pick_context(space, context.camera)? != context {
            return None;
        }
        self.resident.get(space)?.index.pick_hit(ray, max_distance)
    }

    #[cfg(test)]
    fn pick_placement(
        &self,
        space: &str,
        context: PlacementPickContext,
        ray: Ray3d,
        max_distance: f32,
    ) -> Option<usize> {
        self.pick_placement_hit(space, context, ray, max_distance)
            .map(|hit| hit.ordinal)
    }

    pub(crate) fn startup_mesh_coverage(
        &self,
        space: &str,
        meshes: &MeshStream,
        physical_meshes: &Query<&Mesh3d>,
    ) -> StartupMeshCoverage {
        let room = self.resident.get(space);
        let mut slots = Vec::new();
        if let Some(room) = room {
            for (&slot, group) in &room.mesh_groups {
                slots.push(meshes.startup_slot(
                    slot,
                    group.bound,
                    group.draws.iter().map(|&d| {
                        let (entity, cached, _) = room.assets[d];
                        let physical = physical_meshes.get(entity).ok().map(|mesh| mesh.id());
                        let pixels = room.static_draws.lod(d).map(|lod| lod.pixels);
                        (pixels, physical.filter(|id| cached == Some(*id)))
                    }),
                ));
            }
        }
        // A stale projection or missing physical group cannot make a required slot disappear.
        for slot in meshes
            .main_slots()
            .filter(|s| room.is_none_or(|r| !r.mesh_groups.contains_key(s)))
        {
            slots.push(meshes.startup_slot(slot, None, std::iter::empty()));
        }
        let confirmed = slots.iter().filter(|s| s.ready()).count();
        let room_ready = self.ready(space);
        StartupMeshCoverage {
            ready: room_ready && confirmed == slots.len(),
            room_ready,
            required: slots.len(),
            confirmed,
            slots,
        }
    }

    pub(crate) fn startup_static_groups(
        &self,
        space: &str,
    ) -> impl Iterator<Item = (Entity, Option<AssetId<Mesh>>, u32)> + '_ {
        self.resident.get(space).into_iter().flat_map(|room| {
            room.static_draws
                .counts
                .iter()
                .enumerate()
                .map(|(i, &count)| {
                    let (entity, mesh, _) = room.assets[room.static_draws.start + i];
                    (entity, mesh, count)
                })
        })
    }

    pub fn prepare_view(
        &mut self,
        space: &str,
        camera: Entity,
        reactivated: bool,
        lights: &Query<&DirectionalLight>,
        commands: &mut Commands,
    ) {
        let Some(room) = self.resident.get_mut(space) else {
            return;
        };
        let shadows = room.sun.is_some_and(|sun| {
            lights
                .get(sun)
                .expect("published room sun")
                .shadow_maps_enabled
        });
        if room
            .preparation
            .assign(RoomView { camera, shadows }, reactivated)
        {
            // Warm all layouts even if the current pose faces away from them.
            for (entity, _, _) in room.draws() {
                commands.entity(entity).insert(NoFrustumCulling);
            }
        }
    }

    pub fn resident_names(&self) -> impl Iterator<Item = &str> {
        self.resident.keys().map(String::as_str)
    }

    pub(crate) fn has_skinned_rooms(&self) -> bool {
        self.resident.values().any(|room| room.pose_bytes > 0)
    }

    fn resident_pose_bytes(&self) -> u128 {
        self.resident
            .values()
            .map(|r| u128::from(r.pose_bytes))
            .sum()
    }

    fn available_pose_bytes(&self) -> u128 {
        let retiring: u128 = self
            .retiring_skins
            .iter()
            .map(|r| u128::from(r.bytes))
            .sum();
        u128::from(self.skin_settings.pose_bytes)
            .saturating_sub(self.resident_pose_bytes() + retiring)
    }

    fn release_room(&mut self, name: &str, room: Resident, commands: &mut Commands) {
        if let Some(trace) = &mut self.draw_lod_trace
            && !room.static_draws.lods.is_empty()
        {
            trace.releases.push((name.to_owned(), room.root));
        }
        self.lod_tickets
            .retain(|_, ticket| ticket.draw.root != room.root);
        room.log_batches("release", name);
        if room.pose_bytes != 0 {
            let draws: Vec<_> = room
                .mesh_groups
                .values()
                .filter_map(|g| Some(&g.draws[..g.installed_skins?]))
                .flatten()
                .map(|&i| room.assets[i].0)
                .collect();
            if !draws.is_empty() {
                self.retiring_skins.push(RetiringSkins {
                    bytes: room.pose_bytes,
                    draws,
                });
            }
        }
        commands.entity(room.root).despawn();
        if let Some(root) = room.skinned_root {
            commands.entity(root).despawn();
        }
    }

    fn acknowledge_skin_release(&mut self, registered: impl Fn(Entity) -> bool) {
        self.retiring_skins
            .retain(|room| room.draws.iter().copied().any(&registered));
    }
    pub fn first_texture(&self, space: &str) -> Option<(usize, SubjectBounds)> {
        let room = self.resident.get(space)?;
        let first = room.texture_bindings.first()?;
        Some((first.slot, room.index.subject(first.ordinal).bounds))
    }

    pub fn texture_bindings(
        &self,
    ) -> impl Iterator<Item = (&str, usize, AssetId<StandardMaterial>)> {
        self.resident.iter().flat_map(|(name, room)| {
            room.texture_bindings
                .iter()
                .map(move |b| (name.as_str(), b.slot, b.material))
        })
    }

    pub fn mesh_bounds(&self, space: &str, id: &str) -> Option<SubjectBounds> {
        let room = self.resident.get(space)?;
        let p = room.placements.iter().find(|p| p.record.id == id)?;
        Some(room.index.subject(p.ordinal).bounds)
    }

    pub(crate) fn mesh_placement(&self, space: &str, id: &str) -> Option<BoundPlacement<'_>> {
        let room = self.resident.get(space)?;
        let index = room.placements.iter().position(|p| p.record.id == id)?;
        let p = &room.placements[index];
        let (entity, mesh, material) = room.assets[p.draw];
        let batches = &room.static_draws;
        let member = p
            .draw
            .checked_sub(batches.start)
            .filter(|&i| i < batches.counts.len())
            // The route probes only the three canonical courtyard mesh placements.
            // The worker and this list both preserve authored order within each draw.
            .map(|_| {
                room.placements[..index]
                    .iter()
                    .filter(|other| other.draw == p.draw)
                    .count()
            });
        Some(BoundPlacement {
            record: &p.record,
            entity,
            mesh: mesh?,
            material,
            member,
            lod_pixels: batches.lod(p.draw).map(|lod| lod.pixels),
        })
    }

    fn acknowledge_lods(
        &mut self,
        geometry: &mut MeshStream,
        receipts: impl IntoIterator<Item = StaticLodReceipt>,
    ) -> io::Result<()> {
        for receipt in receipts {
            let std::collections::hash_map::Entry::Occupied(mut entry) =
                self.lod_tickets.entry(receipt.entity)
            else {
                continue;
            };
            let (ticket, wanted, revisit) = if entry.get().sequence == receipt.sequence {
                let t = entry.remove();
                let wanted = t.token.is_some();
                (
                    t.draw,
                    wanted,
                    !wanted || matches!(&receipt.outcome, StaticLodOutcome::Cancelled),
                )
            } else if let Some((sequence, tier)) = entry.get().promoted_from
                && sequence == receipt.sequence
            {
                // A priority boost can supersede a different desired tier.
                // Its predecessor may already have written that earlier target.
                let t = entry.get_mut();
                t.promoted_from = None;
                if !matches!(&receipt.outcome, StaticLodOutcome::Published(_)) {
                    continue;
                }
                (
                    RequestedDraw {
                        tier,
                        ..t.draw.clone()
                    },
                    false,
                    false,
                )
            } else {
                continue;
            };
            let Some(room) = self
                .resident
                .get_mut(ticket.space.as_ref())
                .filter(|room| room.root == ticket.root)
            else {
                continue;
            };
            let (entity, current, material) = &mut room.assets[ticket.draw];
            if *entity != receipt.entity {
                continue;
            }
            let lod = room
                .static_draws
                .lod_mut(ticket.draw)
                .expect("ticket belongs to a spatial draw");
            if revisit {
                room.mesh_groups
                    .get_mut(&ticket.slot)
                    .unwrap()
                    .revisit
                    .push(ticket.draw);
            }
            let handle = match receipt.outcome {
                StaticLodOutcome::Published(handle) => handle,
                StaticLodOutcome::Ordinary(handle) if wanted => {
                    // No render publication happened. Authorize the stock bind
                    // only if this exact target wins the new view projection.
                    let group = room.mesh_groups.get_mut(&ticket.slot).unwrap();
                    group.ordinary.insert(ticket.draw, handle.id());
                    group.revisit.push(ticket.draw);
                    continue;
                }
                _ => continue,
            };
            if *current == Some(handle.id()) {
                continue;
            }
            *current = Some(handle.id());
            if let Some(trace) = &mut self.draw_lod_trace {
                trace.bind(
                    geometry,
                    &ticket.space,
                    room.root,
                    ticket.draw,
                    ticket.slot,
                    ticket.tier.level,
                    handle.id(),
                    lod.members.len(),
                )?;
            }
            geometry.attachments_at(
                ticket.tier,
                handle.id(),
                &ticket.space,
                lod.members
                    .iter()
                    .map(|&i| (room.placements[i].record.as_ref(), *material)),
            );
        }
        Ok(())
    }

    fn revisit_retiring_lods(&mut self, geometry: &MeshStream) {
        if self.lod_tickets.is_empty() {
            return;
        }
        let retiring: std::collections::HashSet<_> = geometry.retiring_handles().collect();
        for ticket in self.lod_tickets.values().filter(|t| !t.urgent) {
            let draw = &ticket.draw;
            if let Some(room) = self.resident.get_mut(draw.space.as_ref())
                && room.root == draw.root
                && room.assets[draw.draw]
                    .1
                    .is_some_and(|active| retiring.contains(&active))
            {
                room.mesh_groups
                    .get_mut(&draw.slot)
                    .unwrap()
                    .revisit
                    .push(draw.draw);
            }
        }
    }

    #[cfg(test)]
    pub fn bind_geometry(
        &mut self,
        geometry: &mut MeshStream,
        projected: &PlacementDemand,
        commands: &mut Commands,
    ) -> io::Result<()> {
        self.bind_geometry_with_publications(geometry, projected, commands, None)
    }

    pub fn bind_geometry_with_publications(
        &mut self,
        geometry: &mut MeshStream,
        projected: &PlacementDemand,
        commands: &mut Commands,
        mut publications: Option<&mut StaticMeshLodRequests>,
    ) -> io::Result<()> {
        #[cfg(feature = "tracy")]
        let _zone = info_span!("streaming.geometry.bind").entered();
        let mut joints_left = self.skin_settings.joints_per_update;
        if let Some(trace) = &mut self.draw_lod_trace {
            trace.release(geometry.frame())?;
        }
        if let Some(p) = &mut publications {
            self.acknowledge_lods(geometry, p.receipts())?;
            if self.lod_retirement_revision != geometry.retirement_revision() {
                self.lod_retirement_revision = geometry.retirement_revision();
                self.revisit_retiring_lods(geometry);
            }
        }
        for (name, room) in &mut self.resident {
            let mut publication_space: Option<Arc<str>> = None;
            let shadows = room.preparation.shadows();
            let view = (projected.revision, shadows);
            let project = projected.draw_pixels(name, shadows);
            for (&slot, group) in &mut room.mesh_groups {
                let Some((tier, mesh)) = geometry.selected(slot) else {
                    continue;
                };
                let id = mesh.id();
                let choices = (group.spatial_count > 0).then(|| geometry.spatial_lods(slot));
                if let Some(choices) = choices {
                    let available = choices.handles();
                    let detail = available[1].is_some();
                    let view_changed = detail && group.view_revision != Some(view);
                    let all = view_changed || available != group.available_meshes;
                    if all || !group.revisit.is_empty() {
                        #[cfg(feature = "tracy")]
                        let _zone = info_span!("streaming.geometry.spatial_draw_lod").entered();
                        let draws = if all {
                            &group.draws[..group.spatial_count]
                        } else {
                            &group.revisit
                        };
                        for &draw in draws {
                            let lod = room
                                .static_draws
                                .lod_mut(draw)
                                .expect("published spatial batch");
                            if view_changed {
                                lod.pixels = project(lod);
                            }
                            let (chosen, chosen_id) =
                                choices.choose(lod.pixels).expect("confirmed group");
                            let (entity, current, material) = &mut room.assets[draw];
                            if let Some(p) = &mut publications
                                && group.ordinary.remove(&draw) != Some(chosen_id)
                                && let Some(active) = *current
                                && (room.preparation.ready()
                                    || self.lod_tickets.contains_key(entity))
                            {
                                let urgent = geometry.retiring(active) || !room.preparation.ready();
                                if let Some(pending) = self.lod_tickets.get_mut(entity) {
                                    if urgent && !pending.urgent {
                                        let target = p.request(
                                            *entity,
                                            geometry.confirmed_handle(chosen).clone(),
                                            true,
                                        );
                                        pending.promoted_from =
                                            Some((pending.sequence, pending.draw.tier));
                                        pending.draw.tier = chosen;
                                        pending.sequence = target.sequence;
                                        pending.token = Some(target);
                                        pending.urgent = true;
                                    } else if pending
                                        .token
                                        .as_ref()
                                        .is_some_and(|t| t.mesh() != chosen_id)
                                    {
                                        // A render may already have acquired this request.
                                        pending.token = None;
                                    }
                                } else if active != chosen_id {
                                    let target = p.request(
                                        *entity,
                                        geometry.confirmed_handle(chosen).clone(),
                                        urgent,
                                    );
                                    self.lod_tickets.insert(
                                        *entity,
                                        LodTicket {
                                            sequence: target.sequence,
                                            token: Some(target),
                                            promoted_from: None,
                                            urgent,
                                            draw: RequestedDraw {
                                                space: publication_space
                                                    .get_or_insert_with(|| Arc::from(name.as_str()))
                                                    .clone(),
                                                root: room.root,
                                                draw,
                                                slot,
                                                tier: chosen,
                                            },
                                        },
                                    );
                                }
                                continue;
                            }
                            if *current == Some(chosen_id) {
                                continue;
                            }
                            *current = Some(chosen_id);
                            commands
                                .entity(*entity)
                                .insert(Mesh3d(geometry.confirmed_handle(chosen).clone()));
                            if let Some(trace) = &mut self.draw_lod_trace {
                                trace.bind(
                                    geometry,
                                    name,
                                    room.root,
                                    draw,
                                    slot,
                                    chosen.level,
                                    chosen_id,
                                    lod.members.len(),
                                )?;
                            }
                            geometry.attachments(
                                chosen,
                                name,
                                lod.members.iter().map(|&member| {
                                    (room.placements[member].record.as_ref(), *material)
                                }),
                            );
                        }
                        group.revisit.clear();
                        group.view_revision = detail.then_some(view);
                        group.available_meshes = available;
                    }
                }
                if group.bound == Some(id) {
                    continue;
                }
                let (_, mesh) = geometry.selected(slot).expect("confirmed group");
                if let Some(cursor) = &mut group.installed_skins
                    && group.bound.is_none()
                {
                    let prepared = geometry
                        .selected_skin(slot)
                        .expect("validated weighted mesh has a prepared rig");
                    let joints = prepared.rig.joints().len();
                    let end = group
                        .members
                        .len()
                        .min(cursor.saturating_add(joints_left / joints));
                    for &i in &group.members[*cursor..end] {
                        let p = &room.placements[i];
                        let (entity, current, _) = &mut room.assets[p.draw];
                        let phase = prepared.rig.phase_seconds(name, &p.record.id);
                        crate::skin::install(
                            commands,
                            *entity,
                            mesh,
                            prepared,
                            phase,
                            self.skin_seconds,
                        );
                        *current = Some(id);
                    }
                    joints_left -= (end - *cursor) * joints;
                    *cursor = end;
                    if end < group.members.len() {
                        continue;
                    }
                } else {
                    for &draw in &group.draws[group.spatial_count..] {
                        let (entity, current, _) = &mut room.assets[draw];
                        *current = Some(id);
                        commands.entity(*entity).insert(Mesh3d(mesh.clone()));
                    }
                }
                if group.bound.is_none() {
                    room.preparation = Preparation::Unassigned;
                }
                group.bound = Some(id);
                if group.members.is_empty() {
                    continue;
                }
                geometry.attachments(
                    tier,
                    name,
                    group.members.iter().map(|&member| {
                        let p = &room.placements[member];
                        (p.record.as_ref(), room.assets[p.draw].2)
                    }),
                );
            }
        }
        if let Some(trace) = &mut self.draw_lod_trace {
            trace.flush()?;
        }
        Ok(())
    }

    pub(crate) fn terrain_rooms(
        &self,
    ) -> impl Iterator<Item = (&str, Entity, u64, &Arc<crate::terrain::PageSource>)> {
        self.resident.iter().filter_map(|(name, room)| {
            Some((
                name.as_str(),
                room.root,
                room.revision,
                room.terrain.as_ref()?,
            ))
        })
    }

    pub(crate) fn bind_coarse(
        &mut self,
        space: &str,
        entity: Entity,
        mesh: AssetId<Mesh>,
        material: UntypedAssetId,
    ) -> bool {
        let room = self.resident.get_mut(space).expect("current terrain room");
        room.terrain_draws
            .insert(entity, (entity, Some(mesh), material));
        !room.preparation.ready()
    }

    pub(crate) fn unbind_coarse(&mut self, space: &str, entity: Entity) {
        let room = self.resident.get_mut(space).expect("current terrain room");
        room.terrain_draws.remove(&entity);
    }

    pub(crate) fn bind_terrain_lod(&mut self, space: &str, entity: Entity, mesh: AssetId<Mesh>) {
        self.resident
            .get_mut(space)
            .expect("current terrain room")
            .terrain_draws
            .get_mut(&entity)
            .expect("bound terrain page")
            .1 = Some(mesh);
    }

    pub(crate) fn set_coverage(&mut self, space: &str, covered: bool) {
        self.resident
            .get_mut(space)
            .expect("current terrain room")
            .coverage_ready = covered;
    }

    pub(crate) fn covered_at(
        &self,
        terrain: &crate::terrain::TerrainStream,
        space: &str,
        eye: Vec3,
    ) -> bool {
        self.resident.get(space).is_some_and(|r| {
            r.revision == r.requested_revision
                && (r.terrain.is_none() || terrain.covered_at(space, r.root, eye))
        })
    }

    #[cfg(test)]
    pub(crate) fn mark_test_view_ready(&mut self, space: &str) {
        self.aperture_ready = true;
        let room = self.resident.get_mut(space).unwrap();
        room.coverage_ready = true;
        room.preparation = Preparation::Ready(RoomView {
            camera: Entity::PLACEHOLDER,
            shadows: false,
        });
    }

    #[cfg(test)]
    pub(crate) fn terrain_draw_count(&self, space: &str) -> usize {
        self.resident[space].terrain_draws.len()
    }

    #[cfg(test)]
    pub(crate) fn register_test_terrain(
        &mut self,
        name: &str,
        root: Entity,
        source: Arc<crate::terrain::PageSource>,
    ) {
        self.resident.insert(
            name.to_owned(),
            Resident {
                pose_bytes: 0,
                static_draws: StaticDraws::default(),
                terrain: Some(source),
                terrain_draws: default(),
                coverage_ready: false,
                sun: None,
                index: PlacementIndex::new(Vec::new()),
                texture_slots: Vec::new(),
                texture_bindings: Vec::new(),
                mesh_groups: BTreeMap::new(),
                root,
                skinned_root: None,
                layer: 1,
                revision: self.revision,
                requested_revision: self.revision,
                assets: Vec::new(),
                placements: Vec::new(),
                preparation: Preparation::default(),
            },
        );
    }

    pub fn loading(&self) -> Option<&str> {
        self.inflight.as_ref().map(|l| l.space.as_str())
    }

    pub fn layers(&self, space: &str) -> RenderLayers {
        self.resident
            .get(space)
            .map_or_else(RenderLayers::none, |room| RenderLayers::layer(room.layer))
    }

    fn layer_for_publish(&self, space: &str) -> Option<usize> {
        if let Some(room) = self.resident.get(space) {
            return Some(room.layer);
        }
        ROOM_LAYERS
            .into_iter()
            .find(|layer| self.resident.values().all(|room| room.layer != *layer))
    }
}

fn pipeline_ready(cache: &PipelineCache, id: CachedRenderPipelineId) -> Result<bool, String> {
    match cache.get_render_pipeline_state(id) {
        CachedPipelineState::Ok(_) => Ok(true),
        CachedPipelineState::Err(
            ShaderCacheError::ShaderNotLoaded(_) | ShaderCacheError::ShaderImportNotYetAvailable,
        )
        | CachedPipelineState::Queued
        | CachedPipelineState::Creating(_) => Ok(false),
        CachedPipelineState::Err(err) => Err(format!("pipeline {id:?}: {err}")),
    }
}

#[derive(SystemParam)]
pub struct SunReadiness<'w, 's> {
    lights: Query<'w, 's, (&'static MainEntity, &'static ExtractedDirectionalLight)>,
    phases: Res<'w, ViewBinnedRenderPhases<Shadow>>,
    pending: Res<'w, PendingShadowQueues>,
}

impl SunReadiness<'_, '_> {
    fn ready_batches(
        &self,
        sun: Entity,
        camera: Entity,
        shadows: bool,
        pipelines: &PipelineCache,
    ) -> Result<Option<usize>, String> {
        let Some((_, light)) = self.lights.iter().find(|(id, _)| id.id() == sun) else {
            return Ok(None);
        };
        if light.shadow_maps_enabled != shadows {
            return Ok(None);
        }
        let mut batch_count = 0;
        if shadows {
            for index in 0..light.cascade_shadow_config.bounds.len() {
                let view = RetainedViewEntity::new(sun.into(), Some(camera.into()), index as u32);
                let (Some(phase), Some(queue)) = (self.phases.get(&view), self.pending.get(&view))
                else {
                    return Ok(None);
                };
                if !queue.current_frame.is_empty() {
                    return Ok(None);
                }
                // A legitimately empty cascade is ready. Check pipelines only for
                // actual queued shadow draws, including the portal camera's cascades.
                let batches = phase
                    .multidrawable_meshes
                    .keys()
                    .chain(phase.batchable_meshes.keys().map(|(batch, _)| batch))
                    .chain(phase.unbatchable_meshes.keys().map(|(batch, _)| batch));
                for batch in batches {
                    batch_count += 1;
                    if !pipeline_ready(pipelines, batch.pipeline)? {
                        return Ok(None);
                    }
                }
            }
        }
        Ok(Some(batch_count))
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Readiness inspects the actual mesh, material, skin, instance and light render resources"
)]
pub fn gpu_readiness(
    mut main_world: ResMut<MainWorld>,
    skins: Res<bevy::pbr::SkinUniforms>,
    meshes: Res<RenderAssets<RenderMesh>>,
    materials: Res<ErasedRenderAssets<PreparedMaterial>>,
    pipelines: Res<PipelineCache>,
    specialized: Res<SpecializedMaterialPipelineCache>,
    sunlight: SunReadiness,
    buffers: Option<Res<StaticMeshInstanceBuffers>>,
) {
    #[cfg(feature = "tracy")]
    let _zone = info_span!("streaming.ack.room").entered();
    if !main_world.resource::<Stream>().retiring_skins.is_empty() {
        main_world
            .resource_mut::<Stream>()
            .acknowledge_skin_release(|e| skins.skin_index(e.into()).is_some());
    }
    let stream = main_world.resource::<Stream>();
    if stream.aperture_ready
        && stream
            .resident
            .values()
            .all(|room| room.preparation.ready())
    {
        return;
    }
    let Some(surface) = main_world.get_resource::<Surface>() else {
        return;
    };
    let (main, aperture) = (surface.main_camera, surface.entity);
    let draw_ready = |camera: Entity, mesh: Entity| -> Result<bool, String> {
        let view = RetainedViewEntity::new(camera.into(), None, 0);
        let Some(id) = specialized
            .get(&view)
            .and_then(|draws| draws.get(&bevy::render::sync_world::MainEntity::from(mesh)))
        else {
            return Ok(false);
        };
        pipeline_ready(&pipelines, *id)
            .map_err(|err| format!("view {camera:?}, mesh {mesh:?}: {err}"))
    };
    let result =
        main_world.resource_scope(|world, mut stream: Mut<Stream>| -> Result<(), String> {
            if !stream.aperture_ready {
                stream.aperture_ready = draw_ready(main, aperture)?;
            }
            for (name, room) in &mut stream.resident {
                let Some(view) = room.preparation.check() else {
                    continue;
                };
                let shadow_batches = if let Some(sun) = room.sun {
                    let Some(batches) = sunlight.ready_batches(sun, view.camera, view.shadows, &pipelines)? else { continue };
                    batches
                } else { 0 };
                if !room.covered() { continue; }
                if room.mesh_groups.values().any(|g|g.installed_skins.is_some_and(|built|built < g.draws.len())) {
                    continue;
                }
                let mut ready = true;
                for (entity, mesh, material) in room.draws() {
                    ready &= mesh.is_some_and(|id| meshes.get(id).is_some())
                        && draw_ready(view.camera, entity)?
                        && materials.get(material).is_some();
                }
                for (i, &count) in room.static_draws.counts.iter().enumerate() {
                    let (entity, mesh, _) = room.assets[room.static_draws.start + i];
                    ready &= mesh.and_then(|mesh| buffers.as_ref()?.instance_count(entity.into(), mesh)) == Some(count);
                }
                if room.pose_bytes != 0 {
                    ready &= room.mesh_groups.values().filter(|g|g.installed_skins.is_some()).flat_map(|g|&g.draws)
                        .all(|&i|skins.skin_index(room.assets[i].0.into()).is_some());
                }
                if ready {
                    if room.pose_bytes != 0 {
                        info!("skin_gpu_ready space={name} pose_reserved_bytes={} staging_bytes={} current_buffer_bytes={} previous_buffer_bytes={}",
                            room.pose_bytes, skins.current_staging_buffer.len()*size_of::<Mat4>(), skins.current_buffer.size(), skins.prev_buffer.size());
                    }
                    room.log_batches("gpu_ready", name);
                    room.preparation = Preparation::Ready(view);
                    for (entity, _, _) in room.draws() {
                        world.entity_mut(entity).remove::<NoFrustumCulling>();
                    }
                    info!(
                        "GPU ready {name} view={} shadows_enabled={} shadow_batches={shadow_batches}",
                        if view.camera == main { "main" } else { "portal" }, view.shadows
                    );
                }
            }
            Ok(())
        });
    if let Err(err) = result {
        error!("scene draw preparation failed: {err}");
        main_world.write_message(AppExit::error());
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Scene streaming declares its ECS resource access"
)]
pub fn stream_spaces(
    mut commands: Commands,
    index: Res<SceneIndex>,
    pilot: Res<Pilot>,
    window: Single<&Window, With<PrimaryWindow>>,
    mut editor: Option<ResMut<Editor>>,
    mut stream: ResMut<Stream>,
    water_normals: Res<WaterNormals>,
    exterior: Option<Res<ExteriorView>>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    mut shared: Local<PlacementAssets>,
    device: Option<Res<RenderDevice>>,
    mut exit: MessageWriter<AppExit>,
) {
    #[cfg(feature = "tracy")]
    let _zone = info_span!("streaming.update.room").entered();
    let target = portal::candidate(&index, &pilot, portal::aspect(&window))
        .filter(|c| c.demand)
        .map(|c| c.target.space.as_str());
    let wanted = |s: &str| s == pilot.space || Some(s) == target;
    stream.held_skins.retain(|name, held| {
        wanted(name)
            && editor.as_ref().map_or(0, |e| e.world.scene_revision(name)) == held.author_revision
    });
    let primary_demand = stream
        .held_skins
        .get(&pilot.space)
        .filter(|h| h.revision == stream.room_revision(&pilot.space))
        .map(|h| h.bytes);
    let budget = u128::from(stream.skin_settings.pose_bytes);
    if let Some(required) = primary_demand
        && required > budget
    {
        error!(
            "main room {} needs {required} logical skin pose bytes, budget {budget}",
            pilot.space
        );
        exit.write(AppExit::error());
        return;
    }
    let preempt_optional =
        primary_demand.is_some_and(|required| required + stream.resident_pose_bytes() > budget);
    let gone: Vec<_> = stream
        .resident
        .iter()
        .filter(|(name, room)| {
            !wanted(name)
                || (preempt_optional && name.as_str() != pilot.space && room.pose_bytes != 0)
        })
        .map(|(name, _)| name.clone())
        .collect();
    for name in gone {
        let room = stream.resident.remove(&name).unwrap();
        stream.release_room(&name, room, &mut commands);
        stream.placement_revision += 1;
        if let Some(e) = editor.as_deref_mut() {
            e.world.evict_scene(&name);
            stream.note_authoring("evict", None, &name, (0, 0), Some(e), &mut exit);
        }
        info!("release {name}");
    }
    stream.failed.retain(|name, generation| {
        wanted(name) && editor.as_ref().map_or(0, |e| e.world.scene_revision(name)) == *generation
    });
    let requested = stream
        .inflight
        .as_ref()
        .map_or(0, |l| stream.room_revision(&l.space));
    if let Some(load) = stream.inflight.as_mut() {
        load.cancelled |= !wanted(&load.space)
            || load.revision != requested
            || (load.source == "authoring"
                && editor
                    .as_ref()
                    .is_some_and(|e| e.world.scene_revision(&load.space) != load.author_revision));
        if let Some(result) = block_on(poll_once(&mut load.task)) {
            let load = stream.inflight.take().expect("polled active load");
            let work = (
                result.raw_bytes,
                result
                    .result
                    .as_ref()
                    .ok()
                    .and_then(|r| match r {
                        LoadedRoom::Admission(_, authoring) => authoring.as_ref(),
                        LoadedRoom::Refresh(_) => None,
                    })
                    .and_then(|a| a.scene().terrain.as_ref())
                    .map_or(0, |t| {
                        t.samples.capacity() * size_of::<mundus_world::TerrainSample>()
                    }),
            );
            let mut event = "discard";
            if load.cancelled {
                stream.discarded += 1;
                info!("discard {}", load.space);
            } else {
                match result.result {
                    Ok(LoadedRoom::Refresh(poses)) => {
                        let room = stream
                            .resident
                            .get_mut(&load.space)
                            .expect("current pose request");
                        authoring::apply_poses(room, &load.space, poses, &mut commands);
                        room.revision = load.revision;
                        stream.placement_revision += 1;
                        event = "refresh";
                    }
                    Ok(LoadedRoom::Admission(mut room, authoring)) => {
                        let exterior = exterior.as_deref().copied().unwrap_or_default();
                        if stream.terrain_clumps
                            && room.grass_patch_count > 0
                            && let Some(source) = &mut room.terrain
                        {
                            let source = Arc::get_mut(source).expect("unpublished terrain source");
                            source.enable_grass_geometry(stream.tuft_templates.clone());
                            if let Some((range, detail_radius)) = stream.terrain_blade_fade {
                                source.enable_blade_fade(range, detail_radius);
                            }
                        }
                        let required = room.placements.pose_bytes;
                        let available = stream.available_pose_bytes();
                        if required > available {
                            info!(
                                "skin_budget_hold space={} required={required} available={available} budget={budget}",
                                load.space
                            );
                            stream.held_skins.insert(
                                load.space.clone(),
                                HeldSkins {
                                    bytes: required,
                                    revision: load.revision,
                                    author_revision: load.author_revision,
                                },
                            );
                            return;
                        }
                        stream.held_skins.remove(&load.space);
                        let Some(layer) = stream.layer_for_publish(&load.space) else {
                            error!("no render layer available for {}", load.space);
                            exit.write(AppExit::error());
                            return;
                        };
                        let layers = RenderLayers::layer(layer);
                        if let Some(a) = authoring
                            && !editor
                                .as_deref_mut()
                                .expect("authoring request")
                                .world
                                .install_scene(*a)
                        {
                            stream.discarded += 1;
                            stream.note_authoring(
                                "discard",
                                Some(&load),
                                &load.space,
                                work,
                                editor.as_deref(),
                                &mut exit,
                            );
                            return;
                        }
                        event = "install";
                        let mut assets = Vec::with_capacity(room.objects.len());
                        let mut texture_bindings = Vec::new();
                        let mut material_pairs = std::collections::HashSet::new();
                        let mut mesh_groups = BTreeMap::<usize, MeshGroup>::new();
                        let mut placements = Vec::new();
                        let mut static_draws = StaticDraws {
                            reserved_bytes: room.static_batches.reserved_bytes,
                            ..default()
                        };
                        let space_id: Arc<str> = load.space.as_str().into();
                        let mut sun_entity = None;
                        let skinned_root = (required != 0).then(|| {
                            commands
                                .spawn((Transform::IDENTITY, Visibility::default()))
                                .id()
                        });
                        let root = commands
                            .spawn((Transform::default(), Visibility::default()))
                            .with_children(|parent| {
                                if let Some(sun) = &room.sun {
                                    sun_entity = Some(
                                        parent
                                            .spawn((
                                                environment::sunlight(sun, exterior),
                                                layers.clone(),
                                            ))
                                            .id(),
                                    );
                                }
                                for mut obj in room.objects {
                                    let mesh = meshes.add(obj.mesh);
                                    if obj.water.is_some() {
                                        obj.material.normal_map_texture =
                                            Some(water_normals.0.clone());
                                        if let Some(water) = exterior.water {
                                            obj.material.perceptual_roughness = water.roughness;
                                        }
                                    }
                                    let mat = materials.add(obj.material);
                                    let ids = (mesh.id(), mat.id());
                                    let mut entity = parent.spawn((
                                        Mesh3d(mesh),
                                        MeshMaterial3d(mat),
                                        obj.transform,
                                        layers.clone(),
                                    ));
                                    if let Some(flow) = obj.water {
                                        entity.insert((NotShadowCaster, flow));
                                    }
                                    assets.push((entity.id(), Some(ids.0), ids.1));
                                }
                                static_draws.start = assets.len();
                                for batch in room.static_batches.groups {
                                    let p = &room.placements.records[batch.first];
                                    let base = &index.0.base_objects[index.2.bases[&p.base]];
                                    let subject = room.placements.index.subject(batch.first);
                                    let mat = shared.material(
                                        base.color,
                                        base.alpha,
                                        subject.texture,
                                        &mut materials,
                                    );
                                    let material = mat.id();
                                    let mut entity = parent.spawn((
                                        Transform::IDENTITY,
                                        MeshMaterial3d(mat),
                                        layers.clone(),
                                        batch.instances,
                                        batch.bounds,
                                        NoAutoAabb,
                                        NoAutomaticBatching,
                                    ));
                                    let mesh = match batch.geometry {
                                        batches::BatchGeometry::Mesh(slot) => {
                                            let group = mesh_groups.entry(slot).or_default();
                                            group.draws.push(assets.len());
                                            if stream.static_mesh_batch_spatial_lod {
                                                group.spatial_count += 1;
                                            }
                                            None
                                        }
                                        batches::BatchGeometry::Primitive(slot) => {
                                            let BaseGeometry::Primitive { primitive } = &base.geometry else {
                                                unreachable!("prepared primitive batch");
                                            };
                                            let mesh = shared.primitive(slot, *primitive, &mut meshes);
                                            let id = mesh.id();
                                            entity.insert(Mesh3d(mesh));
                                            Some(id)
                                        }
                                    };
                                    let entity = entity.id();
                                    if let BaseAlpha::Mask { cutoff } = base.alpha {
                                        debug!(target: "mundus_mask_pages",
                                            space = %load.space, representative = %p.id,
                                            entity_bits = entity.to_bits(), count = batch.count,
                                            geometry = if mesh.is_some() { "primitive" } else { "mesh" },
                                            cutoff_bits = cutoff.to_bits(), texture_slot = ?subject.texture,
                                            "mask batch installed"
                                        );
                                    }
                                    assets.push((entity, mesh, material));
                                    static_draws.counts.push(batch.count);
                                    if stream.static_mesh_batch_spatial_lod {
                                        static_draws.lods.push(matches!(batch.geometry, batches::BatchGeometry::Mesh(_)).then(|| SpatialDraw::new(batch.bounds, batch.max_member_widths, batch.count)));
                                    }
                                }
                                let mut skinned_bounds =
                                    room.placements.skinned_bounds.into_iter().peekable();
                                for (ordinal, p) in room.placements.records.into_iter().enumerate()
                                {
                                    let subject = room.placements.index.subject(ordinal);
                                    let p = Arc::new(p);
                                    let draw = if let Some(&Some(batch)) =
                                        room.static_batches.by_ordinal.get(ordinal)
                                    {
                                        static_draws.start + batch
                                    } else {
                                        let base_slot = index.2.bases[&p.base];
                                        let base = &index.0.base_objects[base_slot];
                                        let mat = shared.material(
                                            base.color,
                                            base.alpha,
                                            subject.texture,
                                            &mut materials,
                                        );
                                        let material = mat.id();
                                        let skin_bounds = skinned_bounds
                                            .next_if(|(i, _)| *i == ordinal)
                                            .map(|(_, bounds)| bounds);
                                        let (placement_transform, placement_root) = if skin_bounds
                                            .is_some()
                                        {
                                            (
                                                crate::skin::placed_transform(p.pose),
                                                skinned_root.expect("admitted skinned placement"),
                                            )
                                        } else {
                                            (transform(p.pose), parent.target_entity())
                                        };
                                        let mut entity = parent.commands_mut().spawn((
                                            ChildOf(placement_root),
                                            MeshMaterial3d(mat),
                                            placement_transform,
                                            layers.clone(),
                                            PlacementIdentity {
                                                space: space_id.clone(),
                                                record: p.clone(),
                                            },
                                        ));
                                        if matches!(base.alpha, BaseAlpha::Blend { .. }) {
                                            entity.insert(NotShadowCaster);
                                        }
                                        let draw = assets.len();
                                        let mesh = match &base.geometry {
                                            BaseGeometry::Primitive { primitive } => {
                                                let mesh = shared.primitive(
                                                    base_slot,
                                                    *primitive,
                                                    &mut meshes,
                                                );
                                                let id = mesh.id();
                                                entity.insert(Mesh3d(mesh));
                                                Some(id)
                                            }
                                            BaseGeometry::Mesh { .. } => {
                                                let slot =
                                                    subject.mesh.expect("prepared mesh placement");
                                                let group = mesh_groups.entry(slot).or_default();
                                                if let Some(bounds) = skin_bounds {
                                                    entity.insert((bounds, NoAutoAabb));
                                                    group.installed_skins = Some(0);
                                                } else {
                                                    let local = index.0.meshes[slot].bounds;
                                                    entity.insert(
                                                        bevy::camera::primitives::Aabb::from_min_max(
                                                            local.min.into(),
                                                            local.max.into(),
                                                        ),
                                                    );
                                                }
                                                group.draws.push(draw);
                                                None
                                            }
                                        };
                                        assets.push((entity.id(), mesh, material));
                                        draw
                                    };
                                    let material = assets[draw].2;
                                    if let Some(slot) = subject.mesh {
                                        if let Some(lod) = static_draws.lod_mut(draw) {
                                            lod.members.push(placements.len());
                                        } else {
                                            mesh_groups.get_mut(&slot).expect("published mesh draw").members.push(placements.len());
                                        }
                                        placements.push(MeshPlacement {
                                            record: p,
                                            ordinal,
                                            draw,
                                        });
                                    }
                                    if let Some(slot) = subject.texture
                                        && material_pairs.insert((slot, material))
                                    {
                                        texture_bindings.push(TextureBinding {
                                            slot,
                                            ordinal,
                                            material,
                                        });
                                    }
                                }
                                debug_assert!(skinned_bounds.next().is_none());
                            })
                            .id();
                        info!(
                            "publish {} water_surfaces={} grass_patches={} sun={} authored_shadows={}",
                            load.space,
                            room.water_count,
                            room.grass_patch_count,
                            room.sun.is_some(),
                            room.sun.as_ref().is_some_and(|s| s.shadows)
                        );
                        let room = Resident {
                            pose_bytes: required as u64, // admitted against a u64 budget
                            static_draws,
                            terrain: room.terrain,
                            terrain_draws: default(),
                            coverage_ready: false,
                            sun: sun_entity,
                            index: room.placements.index,
                            texture_slots: texture_bindings
                                .iter()
                                .map(|b| b.slot)
                                .collect::<BTreeSet<_>>()
                                .into_iter()
                                .collect(),
                            texture_bindings,
                            mesh_groups,
                            root,
                            skinned_root,
                            layer,
                            revision: load.revision,
                            requested_revision: load.revision,
                            assets,
                            placements,
                            preparation: Preparation::default(),
                        };
                        if let Some(previous) = stream.resident.insert(load.space.clone(), room) {
                            stream.release_room(&load.space, previous, &mut commands);
                        }
                        stream.resident[&load.space].log_batches("install", &load.space);
                        stream.placement_revision += 1;
                    }
                    Err(err) => {
                        event = "failure";
                        error!("loading {}: {err}", load.space);
                        if load.space == pilot.space && !stream.resident.contains_key(&load.space) {
                            exit.write(AppExit::error());
                        }
                        stream
                            .failed
                            .insert(load.space.clone(), load.author_revision);
                    }
                }
            }
            stream.note_authoring(
                event,
                Some(&load),
                &load.space,
                work,
                editor.as_deref(),
                &mut exit,
            );
        }
    }
    if stream.inflight.is_some() {
        return;
    }
    // All result payloads have been published or dropped. Save validation and room reads share
    // this admission point so the next room cannot overlap a temporary validation scene.
    if let Some(e) = editor.as_deref_mut()
        && let Err(err) = stream.service_save(e)
    {
        error!("authoring save evidence: {err}");
        exit.write(AppExit::error());
        return;
    }
    let next = std::iter::once(pilot.space.as_str())
        .chain(target)
        .find(|s| {
            (*s == pilot.space || stream.resident.contains_key(&pilot.space))
                && !stream.held_skins.get(*s).is_some_and(|h| {
                    h.revision == stream.room_revision(s) && h.bytes > stream.available_pose_bytes()
                })
                && !stream.failed.contains_key(*s)
                && !stream
                    .resident
                    .get(*s)
                    .is_some_and(|r| r.revision == r.requested_revision)
        });
    let Some(name) = next else { return };
    let Some(space) = index.space(name) else {
        return;
    };
    let space = space.clone();
    let author_revision = editor.as_ref().map_or(0, |e| e.world.scene_revision(name));
    let input = if let Some(e) = &editor {
        if let Some(scene) = e.world.scene(name) {
            Some(authoring::EditorInput::Resident(scene.placements.clone()))
        } else {
            match e.world.begin_scene_load(name) {
                Ok(request) => Some(authoring::EditorInput::Load(request)),
                Err(err) => {
                    error!("authoring request for {name}: {err}");
                    exit.write(AppExit::error());
                    return;
                }
            }
        }
    } else {
        None
    };
    let vfs = Arc::clone(&stream.vfs);
    let slots = Arc::clone(&index.2);
    let index = Arc::clone(&index.0);
    // There is a single room admission worker. Its budget cannot shrink before
    // publication: other rooms may only leave while this request is in flight.
    let bytes =
        if input.is_none() && index.representation == mundus_world::WorldRepresentation::Cooked {
            stream
                .resident
                .values()
                .fold(stream.static_mesh_batch_gpu_bytes, |left, room| {
                    left.saturating_sub(room.static_draws.reserved_bytes)
                })
        } else {
            0
        };
    let capacity = if bytes > 0 {
        device.as_deref().map_or(0, StaticMeshInstances::capacity)
    } else {
        0
    };
    let cell_meters = stream.static_mesh_batch_cell_meters;
    let delay = stream.delay;
    info!("request {name}");
    stream.requested += 1;
    let load = Load {
        id: u64::from(stream.requested),
        space: name.to_owned(),
        revision: stream.room_revision(name),
        source: input.as_ref().map_or("runtime", |i| i.source()),
        author_revision,
        cancelled: false,
        task: IoTaskPool::get().spawn(async move {
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
            let mut raw_bytes = 0;
            let result = if let Some(input) = input {
                input.prepare(&vfs, space.bounds, &index, &slots, &mut raw_bytes)
            } else {
                read_runtime(&vfs, &space, &index, &slots).map(|mut room| {
                    room.static_batches = batches::BatchPlan::build(
                        &room.placements,
                        &index,
                        &slots,
                        space.bounds.min,
                        cell_meters,
                        capacity,
                        bytes,
                    );
                    LoadedRoom::Admission(room, None)
                })
            };
            LoadResult { raw_bytes, result }
        }),
    };
    stream.note_authoring(
        "request",
        Some(&load),
        name,
        (0, 0),
        editor.as_deref(),
        &mut exit,
    );
    stream.inflight = Some(load);
}

fn read_runtime(
    vfs: &Vfs,
    space: &mundus_world::Space,
    index: &mundus_world::WorldIndex,
    slots: &crate::ModelSlots,
) -> Result<PreparedRoom, String> {
    let key = &space.scene;
    let scene = {
        let bytes = {
            #[cfg(feature = "tracy")]
            let _zone = info_span!("streaming.worker.room.read").entered();
            vfs.read(key).map_err(|e| format!("{key}: {e}"))?
        };
        #[cfg(feature = "tracy")]
        let _zone = info_span!("streaming.worker.room.decode").entered();
        SpaceScene::from_bytes(&bytes).map_err(|e| format!("{key}: {e}"))?
    };
    scene
        .check_in_space(
            space,
            index.representation,
            |id| slots.bases.get(id).map(|&i| &index.base_objects[i]),
            |id| slots.meshes.get(id).map(|&i| &index.meshes[i]),
        )
        .map_err(|e| format!("{key}: {e}"))?;
    prepare(scene, space.bounds, false, index, slots)
}

fn prepare(
    scene: SpaceScene,
    bounds: mundus_world::Bounds,
    editor: bool,
    index: &mundus_world::WorldIndex,
    slots: &crate::ModelSlots,
) -> Result<PreparedRoom, String> {
    #[cfg(feature = "tracy")]
    let _zone = info_span!("streaming.worker.room.prepare").entered();
    let mut objects = Vec::new();
    let water_count = scene.water_surfaces.len();
    for surface in scene.water_surfaces {
        let (mesh, material, flow) = environment::water(surface)?;
        objects.push(Object {
            mesh,
            material,
            water: Some(flow),
            transform: Transform::IDENTITY,
        });
    }
    let grass_patch_count = scene.grass_patches.len();
    use crate::terrain::{PageData, PageSource};
    let terrain = match (scene.terrain_pages, scene.terrain) {
        (Some(layout), None) => Some((
            layout,
            if editor {
                PageData::Editor
            } else {
                PageData::Cooked
            },
        )),
        (None, Some(terrain)) => Some(((&terrain).into(), PageData::Authoring(terrain))),
        (None, None) => None,
        (Some(_), Some(_)) => return Err("conflicting terrain representations".into()),
    }
    .map(|(layout, data)| Arc::new(PageSource::new(layout, data, scene.grass_patches, bounds)));
    Ok(PreparedRoom {
        static_batches: batches::BatchPlan::default(),
        placements: PreparedPlacements::new(scene.placements, index, slots, editor)?,
        objects,
        sun: scene.sun,
        water_count,
        grass_patch_count,
        terrain,
    })
}

#[derive(PartialEq, Eq, PartialOrd, Ord, Hash)]
enum AlphaKey {
    Opaque,
    Mask(u32),
    Blend(u32),
}

#[derive(PartialEq, Eq, Hash)]
struct MaterialKey {
    color: [u32; 3],
    texture: Option<usize>,
    alpha: AlphaKey,
}

// Non-owning indices let room/entity handles control asset lifetime. A new
// room can acquire a live shared asset or recreate one after the last unload.
#[derive(Default)]
pub struct PlacementAssets {
    primitives: HashMap<usize, Weak<StrongHandle>>,
    materials: HashMap<MaterialKey, Weak<StrongHandle>>,
}

/// All placements clone the same Bevy strong handle. Reacquiring an
/// independent handle from Assets for each placement uses a u16 counter.
pub(crate) fn shared_asset<K: Eq + std::hash::Hash, A: Asset>(
    cache: &mut HashMap<K, Weak<StrongHandle>>,
    key: K,
    assets: &mut Assets<A>,
    create: impl FnOnce() -> A,
) -> Handle<A> {
    let weak = cache.entry(key).or_default();
    if let Some(handle) = weak.upgrade() {
        return Handle::Strong(handle);
    }
    let handle = assets.add(create());
    let Handle::Strong(strong) = &handle else {
        unreachable!("Assets::add returns a strong handle")
    };
    *weak = Arc::downgrade(strong);
    handle
}

impl PlacementAssets {
    fn primitive(
        &mut self,
        slot: usize,
        primitive: Primitive,
        assets: &mut Assets<Mesh>,
    ) -> Handle<Mesh> {
        shared_asset(&mut self.primitives, slot, assets, || match primitive {
            Primitive::Box { size: [x, y, z] } => Mesh::from(Cuboid::new(x, y, z)),
            Primitive::Cylinder { radius, height } => Mesh::from(Cylinder::new(radius, height)),
            Primitive::Sphere { radius } => Mesh::from(Sphere::new(radius)),
        })
    }

    fn material(
        &mut self,
        color: [f32; 3],
        alpha: BaseAlpha,
        texture: Option<usize>,
        assets: &mut Assets<StandardMaterial>,
    ) -> Handle<StandardMaterial> {
        let (alpha, alpha_mode, opacity) = match alpha {
            BaseAlpha::Opaque {} => (AlphaKey::Opaque, AlphaMode::Opaque, 1.0),
            BaseAlpha::Mask { cutoff } => (
                AlphaKey::Mask(cutoff.to_bits()),
                AlphaMode::Mask(cutoff),
                1.0,
            ),
            BaseAlpha::Blend { opacity } => (
                AlphaKey::Blend(opacity.to_bits()),
                AlphaMode::Blend,
                opacity,
            ),
        };
        let key = MaterialKey {
            color: color.map(f32::to_bits),
            texture,
            alpha,
        };
        let [r, g, b] = color;
        shared_asset(&mut self.materials, key, assets, || StandardMaterial {
            base_color: Color::srgba(r, g, b, opacity),
            alpha_mode,
            base_color_texture: texture.map(|_| Handle::default()),
            perceptual_roughness: 0.85,
            ..default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_placements_share_one_handle_and_release_it_together() {
        let mut shared = PlacementAssets::default();
        let mut assets = Assets::<StandardMaterial>::default();
        let handles: Vec<_> = (0..=u16::MAX)
            .map(|_| shared.material([1.; 3], BaseAlpha::default(), None, &mut assets))
            .collect();
        let id = handles[0].id();
        assert!(handles.iter().all(|h| h.id() == id));
        assert_eq!(assets.len(), 1);
        drop(handles);
        assert_ne!(
            shared
                .material([1.; 3], BaseAlpha::default(), None, &mut assets)
                .id(),
            id
        );
    }

    #[test]
    fn placement_ray_preserves_authored_mesh_endpoints_at_f32_extremes() {
        let mut world = mundus_world::WorldIndex::from_bytes(include_bytes!(
            "../../../data/portal-lab/world/portal-lab/index.json"
        ))
        .unwrap();
        let cases = [
            (
                "sculpture",
                [16_777_216.0, -1.0, -1.0],
                [16_777_218.0, 1.0, 1.0],
                4.0,
            ),
            ("obelisk", [-2.0e38, -1.0, -1.0], [2.0e38, 1.0, 1.0], 0.0),
        ];
        let records: Vec<_> = cases
            .into_iter()
            .map(|(id, min, max, z)| {
                world
                    .meshes
                    .iter_mut()
                    .find(|mesh| mesh.id == id)
                    .unwrap()
                    .bounds = mundus_world::Bounds { min, max };
                Placement {
                    id: id.into(),
                    base: id.into(),
                    marker: None,
                    origin: None,
                    pose: mundus_world::Pose {
                        translation: [0.0, 0.0, z],
                        ..mundus_world::Pose::IDENTITY
                    },
                }
            })
            .collect();
        let scene = SceneIndex::new(Arc::new(world));
        let editor = PreparedPlacements::new(records.clone(), &scene.0, &scene.2, true).unwrap();
        let runtime = PreparedPlacements::new(records, &scene.0, &scene.2, false).unwrap();
        for (ordinal, (_, min, max, z)) in cases.into_iter().enumerate() {
            let bounds = editor.index.subject(ordinal).bounds;
            let translation = Vec3::Z * z;
            assert_eq!(
                bounds.world_bounds(),
                [
                    Vec3::from_array(min) + translation,
                    Vec3::from_array(max) + translation,
                ]
            );
            assert!(bounds.center.is_finite() && bounds.radius.is_finite());
            let ray = Ray3d::new(Vec3::new(max[0], 0.0, z + 3.0), Dir3::NEG_Z);
            let hit = editor.index.pick_hit(ray, 2.0).unwrap();
            assert_eq!(hit.ordinal, ordinal);
            assert_eq!(hit.distance, 2.0);
            assert_eq!(runtime.index.pick(ray, 2.0), None);
        }
        assert!(runtime.index.subject(0).bounds.world_bounds()[1].x < cases[0].2[0]);
        assert!(!runtime.index.subject(1).bounds.world_bounds()[1].is_finite());
    }

    #[test]
    fn placement_material_cache_separates_alpha_modes_and_parameters() {
        let mut shared = PlacementAssets::default();
        let mut assets = Assets::<StandardMaterial>::default();
        let mut handles = Vec::new();
        for (alpha, mode, opacity) in [
            (BaseAlpha::default(), AlphaMode::Opaque, 1.0),
            (BaseAlpha::Mask { cutoff: 0.5 }, AlphaMode::Mask(0.5), 1.0),
            (BaseAlpha::Mask { cutoff: 0.7 }, AlphaMode::Mask(0.7), 1.0),
            (BaseAlpha::Blend { opacity: 0.5 }, AlphaMode::Blend, 0.5),
            (BaseAlpha::Blend { opacity: 1.0 }, AlphaMode::Blend, 1.0),
        ] {
            let handle = shared.material([1.; 3], alpha, Some(0), &mut assets);
            let again = shared.material([1.; 3], alpha, Some(0), &mut assets);
            assert_eq!(handle.id(), again.id());
            assert!(!handles.contains(&handle));
            let material = assets.get(&handle).unwrap();
            assert_eq!(material.alpha_mode, mode);
            assert_eq!(material.base_color.alpha(), opacity);
            assert!(material.base_color_texture.is_some());
            handles.push(handle);
        }
    }

    #[test]
    fn changing_camera_shadow_mode_or_reactivating_rtt_requires_a_fresh_render() {
        let mut world = World::new();
        let main = world.spawn_empty().id();
        let portal = world.spawn_empty().id();
        let mut preparation = Preparation::default();
        for (camera, shadows, reactivated) in [
            (main, true, false),
            (portal, true, false),
            (portal, true, true),
            (portal, false, false),
            (portal, true, false),
            (main, true, false),
        ] {
            let view = RoomView { camera, shadows };
            assert!(preparation.assign(view, reactivated));
            assert!(!preparation.ready());
            assert_eq!(preparation.check(), None);
            assert!(!preparation.assign(view, false));
            assert_eq!(preparation.check(), Some(view));
            assert_eq!(preparation.check(), Some(view));
            preparation = Preparation::Ready(view);
            assert!(!preparation.assign(view, false));
            assert!(preparation.ready());
            assert_eq!(preparation.check(), None);
        }
    }

    #[test]
    fn render_layers_follow_residency_past_sixty_four_world_spaces() {
        let mut stream = Stream::new(Arc::new(Vfs::new(vec![])), Duration::ZERO);
        let mut current = String::from("space-0");
        for number in 1..=257 {
            let next = format!("space-{number}");
            let layer = stream.layer_for_publish(&next).unwrap();
            stream.resident.insert(
                next.clone(),
                Resident {
                    pose_bytes: 0,
                    static_draws: StaticDraws::default(),
                    sun: None,
                    terrain: None,
                    terrain_draws: default(),
                    coverage_ready: false,
                    index: PlacementIndex::new(Vec::new()),
                    texture_slots: Vec::new(),
                    texture_bindings: Vec::new(),
                    mesh_groups: BTreeMap::new(),
                    root: Entity::PLACEHOLDER,
                    skinned_root: None,
                    layer,
                    revision: 0,
                    requested_revision: 0,
                    assets: Vec::new(),
                    placements: Vec::new(),
                    preparation: Preparation::default(),
                },
            );
            assert!(!stream.layers(&current).intersects(&stream.layers(&next)));
            assert_eq!(stream.layer_for_publish(&next), Some(layer));
            stream.resident.remove(&current);
            current = next;
        }
        assert_eq!(stream.resident_names().count(), 1);
    }
}
