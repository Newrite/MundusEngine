mod bootstrap;
mod clumps;
pub(crate) mod compact;
mod cover;
pub(crate) mod edit;
mod grass;
pub(crate) use grass::GrassMaterial;
mod live;
mod overview;
mod page;
use bootstrap::Bootstrap;
use edit::{EditPhase, Edits};
#[cfg(test)]
mod tests;
use page::{Built, Cost};
pub(crate) use page::{PageData, PageSource};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    fs::{self, File},
    io::{self, BufWriter, Write},
    num::NonZeroU64,
    ops::Bound::{Excluded, Unbounded},
    path::Path,
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

use crate::{
    Pilot, editor::Editor, environment::GrassCounts, frame_budget::FrameBudget,
    geometry::handle_text, render::Surface, residency::Budgets, stream::Stream,
};
use bevy::{
    app::AppExit,
    asset::{StrongHandle, UntypedAssetId},
    camera::{primitives::Aabb, visibility::NoFrustumCulling},
    ecs::system::EntityCommands,
    prelude::*,
    render::{
        MainWorld,
        mesh::{RenderMesh, RenderMeshBufferInfo, allocator::MeshAllocator},
        render_asset::RenderAssets,
        render_resource::IndexFormat,
        renderer::RenderDevice,
        texture::GpuImage,
    },
    tasks::{IoTaskPool, Task, block_on, poll_once},
};
use mundus_vfs::Vfs;
use mundus_world::TerrainLod;

#[derive(Clone)]
struct Request {
    digest: Option<[u8; 32]>,
    space: Arc<str>,
    root: Entity,
    revision: u64,
    generation: u64,
    edit_epoch: u64,
    coord: [u32; 2],
    lod: TerrainLod,
    view: &'static str,
    cost: Cost,
}
impl Request {
    fn coarse(name: &Arc<str>, room: &Room, coord: Cell) -> Self {
        Self {
            digest: None,
            space: name.clone(),
            root: room.root,
            revision: room.revision,
            generation: 0,
            edit_epoch: 0,
            coord,
            lod: TerrainLod::Coarse,
            view: if room.main { "main" } else { "portal" },
            cost: room.source.coarse_cost(coord),
        }
    }
}

struct PageAssets<'a, 'w> {
    meshes: &'a mut Assets<Mesh>,
    compact: Option<&'a mut compact::UploadAssets<'w>>,
}
impl PageAssets<'_, '_> {
    fn surface(&mut self, mesh: Mesh, page: Option<compact::Page>) -> io::Result<Buffer> {
        let mut buffer = Buffer::new(mesh, self.meshes);
        if let Some(page) = page {
            let assets = self
                .compact
                .as_deref_mut()
                .ok_or_else(|| io::Error::other("missing opt-in compact grass assets"))?;
            buffer.compact = Some(Box::new(page.upload(assets)));
        }
        Ok(buffer)
    }
}

struct Buffer {
    compact: Option<Box<compact::Draw>>,
    mesh: Handle<Mesh>,
    vertices: u32,
    indices: Option<u32>,
}
impl Buffer {
    fn new(mesh: Mesh, assets: &mut Assets<Mesh>) -> Self {
        Self {
            compact: None,
            vertices: mesh.count_vertices() as u32,
            indices: mesh.indices().map(|i| i.len() as u32),
            mesh: assets.add(mesh),
        }
    }
    fn bind_compact(
        &self,
        child: &mut Option<Entity>,
        parent: Entity,
        layers: bevy::camera::visibility::RenderLayers,
        commands: &mut Commands,
    ) {
        if let Some(old) = child.take() {
            commands.entity(old).despawn();
        }
        if let Some(ids) = self.compact_ids() {
            ids.note("bind", self.mesh.id());
        }
        *child = self
            .compact
            .as_ref()
            .map(|draw| draw.spawn(parent, layers, commands));
    }
    fn compact_ids(&self) -> Option<compact::Ids> {
        self.compact.as_deref().map(compact::Draw::ids)
    }
    fn ready(
        &self,
        gpu: &compact::Gpu,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
    ) -> Result<bool, String> {
        Ok(self.uploaded(meshes, allocator)?
            && self
                .compact
                .as_ref()
                .map_or(Ok(true), |d| d.ready(gpu, meshes, allocator))?)
    }
    fn uploaded(
        &self,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
    ) -> Result<bool, String> {
        let id = self.mesh.id();
        let (Some(render), Some(vertices)) = (meshes.get(id), allocator.mesh_vertex_slice(&id))
        else {
            return Ok(false);
        };
        if render.vertex_count != self.vertices || vertices.range.len() < self.vertices as usize {
            return Err("unexpected terrain vertex allocation".into());
        }
        if let Some(count) = self.indices {
            let Some(slice) = allocator.mesh_index_slice(&id) else {
                return Ok(false);
            };
            if !matches!(render.buffer_info,RenderMeshBufferInfo::Indexed{count:n,index_format:IndexFormat::Uint32} if n==count)
                || slice.range.len() < count as usize
            {
                return Err("unexpected terrain index allocation".into());
            }
        }
        if self.indices.is_none() && !matches!(render.buffer_info, RenderMeshBufferInfo::NonIndexed)
        {
            return Err("unexpected indexed grass allocation".into());
        }
        Ok(true)
    }
}
struct Uploaded {
    surface: Buffer,
    grass: Vec<(Buffer, SurfaceMaterial)>,
    counts: GrassCounts,
}
impl Uploaded {
    fn confirmed(
        &self,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
        gpu: &compact::Gpu,
    ) -> Result<bool, String> {
        let materials = &gpu.materials;
        let mut ready = self.surface.ready(gpu, meshes, allocator)?;
        for (grass, material) in &self.grass {
            ready &= materials.get(material.id()).is_some();
            ready &= grass.uploaded(meshes, allocator)?;
        }
        Ok(ready)
    }
}
struct Allocation {
    request: Request,
    buffers: Uploaded,
}
struct Fine {
    allocation: Allocation,
    grass_entities: Vec<Entity>,
}
struct Draw {
    compact_entity: Option<Entity>,
    visible: bool,
    coarse: Allocation,
    fine: Option<Fine>,
    entity: Entity,
    fine_demand: Option<page::FineDemand>,
    bounds: [Vec2; 2],
    held: bool,
    failed: bool,
}
type Cell = [u32; 2];

fn in_radius(cell: Cell, center: Cell, radius: u32) -> bool {
    cell[0].abs_diff(center[0]).max(cell[1].abs_diff(center[1])) <= radius
}

/// The published eye and a requested step can share most or all of a core.
/// For a held crossing the exit is mandatory, with the mapped RTT eye second.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Cores {
    first: Option<Cell>,
    second: Option<Cell>,
}
impl Cores {
    fn contains(self, coord: Cell) -> bool {
        [self.first, self.second]
            .into_iter()
            .flatten()
            .any(|c| in_radius(coord, c, 1))
    }
    fn coords(self, source: &PageSource) -> impl Iterator<Item = Cell> {
        let first = self
            .first
            .into_iter()
            .flat_map(move |c| source.window(c, 1));
        let second = self
            .second
            .into_iter()
            .flat_map(move |c| source.window(c, 1))
            .filter(move |&coord| !self.first.is_some_and(|c| in_radius(coord, c, 1)));
        first.chain(second)
    }
    fn bytes(self, source: &PageSource) -> u128 {
        if !source.local() {
            return source.full_coarse_gpu;
        }
        self.coords(source)
            .map(|coord| u128::from(source.coarse_cost(coord).gpu))
            .sum()
    }
}

type TerrainColors = BTreeMap<u16, [f32; 4]>;

#[derive(Default)]
struct TerrainAppearance {
    colors: TerrainColors,
    grass: Option<crate::config::TerrainGrass>,
}

struct PrefetchHeading {
    root: Entity,
    step: [i32; 2],
    frame: u64,
}

enum SurfaceMaterial {
    Standard(Handle<StandardMaterial>),
    Grass(Handle<grass::GrassMaterial>),
    FadingBlades(Handle<grass::FadingBladeMaterial>),
}

impl SurfaceMaterial {
    fn id(&self) -> UntypedAssetId {
        match self {
            Self::Standard(handle) => handle.id().untyped(),
            Self::Grass(handle) => handle.id().untyped(),
            Self::FadingBlades(handle) => handle.id().untyped(),
        }
    }

    fn insert(&self, entity: &mut EntityCommands) {
        match self {
            Self::Standard(handle) => entity.insert(MeshMaterial3d(handle.clone())),
            Self::Grass(handle) => entity.insert(MeshMaterial3d(handle.clone())),
            Self::FadingBlades(handle) => entity.insert(MeshMaterial3d(handle.clone())),
        };
    }
}

struct DirectOverviewStep {
    frame: u64,
    proposed: Vec2,
    delta: Vec2,
}

struct Room {
    live: live::LiveRoom,
    near_changed: bool,
    root: Entity,
    revision: u64,
    source: Arc<PageSource>,
    appearance: Option<Arc<TerrainAppearance>>,
    material: SurfaceMaterial,
    pages: BTreeMap<usize, Draw>,
    failed_coarse: BTreeSet<[u32; 2]>,
    target: Option<Cell>,
    cores: Cores,
    detail_visible: bool,
    eye: Option<Vec2>,
    direct_overview_step: Option<DirectOverviewStep>,
    main: bool,
    allowed: bool,
    failed: bool,
    ready: bool,
    edits: Edits,
    bootstrap: Option<Bootstrap>,
}
impl Room {
    fn page(&self, coord: [u32; 2]) -> Option<&Draw> {
        self.pages.get(&self.source.index(coord)?)
    }
    fn coverage(&self, eye: Vec2) -> (usize, usize) {
        if !self.source.local() {
            return (self.source.page_count() as usize, self.pages.len());
        }
        self.source.window(self.source.center(eye), 1).fold(
            (0, 0),
            |(required, confirmed), coord| {
                (
                    required + 1,
                    confirmed + usize::from(self.page(coord).is_some()),
                )
            },
        )
    }

    fn covered(&self) -> bool {
        if !self.allowed || self.failed {
            return false;
        }
        if !self.source.local() {
            return self.pages.len() as u64 == self.source.page_count();
        }
        self.cores.first.is_some_and(|center| {
            self.source
                .window(center, 1)
                .all(|coord| self.page(coord).is_some())
        })
    }
    fn withdraws_terrain_as_room(&self) -> bool {
        !self.allowed && !self.main && self.source.is_editor() && !self.source.local()
    }

    fn wants_coarse(&self, coord: Cell) -> bool {
        !self.source.local()
            || self.cores.contains(coord)
            || self
                .eye
                .is_some_and(|eye| in_radius(coord, self.source.center(eye), 2))
    }

    fn requested_cores(&self, budget: u128) -> Cores {
        let eye = self.eye.map(|eye| self.source.center(eye));
        let (first, second) = if self.main {
            (eye, self.target)
        } else {
            (self.target.or(eye), eye)
        };
        let mut cores = Cores {
            first,
            second: second.filter(|s| Some(*s) != first),
        };
        if cores.second.is_some() && cores.bytes(&self.source) > budget {
            cores.second = None;
        }
        cores
    }

    fn missing_coarse(&self, coord: Cell) -> bool {
        self.page(coord).is_none() && !self.failed_coarse.contains(&coord)
    }

    fn next_coarse(&self, prefetch: bool, free: u64) -> Option<Cell> {
        if self.source.local() {
            let missing = |coord: &Cell| self.missing_coarse(*coord);
            if !prefetch {
                return self.cores.coords(&self.source).find(missing);
            }
            return self
                .source
                .window(self.source.center(self.eye?), 2)
                .find(|coord| missing(coord) && self.source.coarse_cost(*coord).gpu <= free);
        }
        let next = self
            .bootstrap
            .as_ref()
            .map_or(self.pages.len(), Bootstrap::next) as u64;
        let width = u64::from(self.source.layout.page_counts()[0]);
        (!prefetch && next < self.source.page_count())
            .then(|| [(next % width) as u32, (next / width) as u32])
    }

    fn distance(&self, coord: [u32; 2]) -> f32 {
        let Some(eye) = self.eye.filter(|_| self.detail_visible) else {
            return f32::INFINITY;
        };
        let [min, max] = self
            .page(coord)
            .expect("distance only for covered pages")
            .bounds;
        eye.distance(eye.clamp(min, max))
    }
    fn detail_candidates(&self, radius: f32) -> Vec<(f32, usize)> {
        let Some(eye) = self.eye.filter(|_| self.detail_visible && radius >= 0.) else {
            return Vec::new();
        };
        let layout = &self.source.layout;
        let [nx, nz] = layout.page_counts();
        let width = f64::from(layout.spacing) * f64::from(mundus_world::TerrainLayout::PAGE_CELLS);
        // Round out by one page before checking published f32 bounds exactly.
        let range = |axis: usize, count: u32| {
            let page = |offset: f32| {
                ((f64::from(eye[axis]) + f64::from(offset) - f64::from(layout.origin[axis]))
                    / width)
                    .floor() as i64
            };
            let start = page(-radius).saturating_sub(1).clamp(0, i64::from(count)) as u32;
            let end = page(radius).saturating_add(2).clamp(0, i64::from(count)) as u32;
            start..end
        };
        let mut candidates = Vec::new();
        let center = self.source.center(eye);
        let fine_range = |axis: usize, count| {
            let mut span = range(axis, count);
            if self.source.local() {
                span.start = span.start.max(center[axis].saturating_sub(2));
                span.end = span.end.min(center[axis].saturating_add(3));
            }
            span
        };
        let columns = fine_range(0, nx);
        for z in fine_range(1, nz) {
            for x in columns.clone() {
                let coord = [x, z];
                let i = self
                    .source
                    .index(coord)
                    .expect("clamped terrain coordinate");
                let Some(draw) = self.pages.get(&i) else {
                    continue;
                };
                let needs_detail = draw.fine.as_ref().is_none_or(|fine| {
                    draw.fine_demand.is_some_and(|demand| {
                        fine.allocation.request.cost.grass_candidates < demand.authored_candidates
                    })
                });
                if needs_detail && !draw.failed && !self.edits.contains(coord) {
                    let distance = self.distance(coord);
                    if distance <= radius {
                        candidates.push((distance, i));
                    }
                }
            }
        }
        candidates.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        candidates
    }

    fn wants(&self, r: &Request, radius: f32) -> bool {
        if r.edit_epoch != 0 && self.source.local() {
            // The transaction follows its resident owner through admission and camera changes.
            // Reconciliation cancels it when that owner's actual binding changes.
            return self.root == r.root
                && self.revision == r.revision
                && self.live.accepts(r)
                && self.page(r.coord).is_some();
        }
        self.allowed
            && !self.failed
            && self.root == r.root
            && self.revision == r.revision
            && (r.edit_epoch == 0 || self.edits.accepts(r))
            && self.wants_coarse(r.coord)
            && (r.lod == TerrainLod::Coarse
                || (self.page(r.coord).is_some() && self.distance(r.coord) <= radius))
    }
}
enum Stage {
    Reading(Task<(Result<Built, String>, u64)>),
    Uploading { buffers: Uploaded, ready: bool },
}
struct Job {
    request: Request,
    stale: bool,
    directional: bool,
    stage: Stage,
}
struct Retired {
    compact: Option<compact::Ids>,
    request: Request,
    ids: Vec<AssetId<Mesh>>,
    counts: GrassCounts,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub(crate) struct StartupTerrainCoverage {
    pub ready: bool,
    pub main_room: bool,
    pub near_allowed: bool,
    pub near_failed: bool,
    pub near_required: usize,
    pub near_confirmed: usize,
    #[serde(flatten)]
    pub overview: overview::StartupOverview,
}

// Limits outstanding retirement records while the render world is delayed.
const RETIREMENT_BACKLOG: usize = 2 * 5 * 5;

type ResidentPage = (Arc<str>, usize);

#[derive(Default)]
struct ResidencyScan {
    after: Option<ResidentPage>,
    requested: bool,
}

impl ResidencyScan {
    fn pending(&self) -> bool {
        self.requested || self.after.is_some()
    }
}

#[derive(Default)]
struct CoarseRecovery {
    after: Option<ResidentPage>,
    spare_coarse: bool,
    revisit: bool,
}

#[derive(Resource)]
pub(crate) struct TerrainStream {
    live_trace: Option<live::Trace>,
    overview: overview::Overview,
    vfs: Arc<Vfs>,
    budgets: Budgets,
    detail_radius_meters: f32,
    edit_capture_budget_us: NonZeroU64,
    residency_budget: Duration,
    residency_scan: ResidencyScan,
    coarse_recovery: Option<CoarseRecovery>,
    live_capture_after: Option<Arc<str>>,
    appearance: Option<Arc<TerrainAppearance>>,
    grass_surface: Option<grass::Surface>,
    shared_grass_bytes: u64,
    delay: Duration,
    rooms: BTreeMap<Arc<str>, Room>,
    job: Option<Job>,
    // Ordinary local pages can share this bounded lane. Editor work, non-local
    // bootstrap, prefetch and Fine continue through the serial owner above.
    coarse_job_limit: usize,
    coarse_jobs: VecDeque<Job>,
    prefetch_heading: Option<PrefetchHeading>,
    retired: Vec<Retired>,
    reserved: u64,
    frame: u64,
    generation: u64,
    device_limit: u64,
    pub radius_override: Option<f32>,
    evaluated_radius: Option<f32>,
    needs_work: bool,
    admission_dirty: bool,
    update_duration: Duration,
    grass_materials: HashMap<[u32; 4], Weak<StrongHandle>>,
    fading_blade_materials: HashMap<[u32; 6], Weak<StrongHandle>>,
    trace: Option<BufWriter<File>>,
}
impl TerrainStream {
    pub fn new(
        vfs: Arc<Vfs>,
        budgets: Budgets,
        overview_budgets: Budgets,
        detail_radius_meters: f32,
        delay: Duration,
        evidence: Option<&Path>,
    ) -> io::Result<Self> {
        let trace = evidence.map(|dir| -> io::Result<_> {
            fs::create_dir_all(dir)?;
            let mut out = BufWriter::new(File::create(dir.join("terrain.csv"))?);
            writeln!(out, "frame,event,space,page_x,page_z,lod,revision,generation,view,logical_bytes,payload_bytes_read,gpu_reserved_bytes,gpu_budget,read_budget,mesh_handle,grass_blades,start,end,read_bound,page_gpu_bytes,grass_candidates,grass_meshes,edit_epoch")?;
            Ok(out)
        }).transpose()?;
        Ok(Self {
            live_trace: live::open_trace(evidence)?,
            overview: overview::Overview::new(overview_budgets, evidence)?,
            vfs,
            budgets,
            detail_radius_meters,
            edit_capture_budget_us: crate::config::DEFAULT_TERRAIN_EDIT_CAPTURE_BUDGET_US,
            residency_budget: Duration::from_micros(
                crate::config::DEFAULT_TERRAIN_RESIDENCY_BUDGET_US.get(),
            ),
            residency_scan: ResidencyScan::default(),
            coarse_recovery: None,
            live_capture_after: None,
            appearance: None,
            grass_surface: None,
            shared_grass_bytes: 0,
            delay,
            rooms: default(),
            job: None,
            coarse_job_limit: 1,
            coarse_jobs: VecDeque::new(),
            prefetch_heading: None,
            retired: default(),
            reserved: 0,
            frame: 0,
            generation: 0,
            device_limit: 0,
            radius_override: None,
            evaluated_radius: None,
            needs_work: true,
            admission_dirty: true,
            update_duration: Duration::ZERO,
            grass_materials: default(),
            fading_blade_materials: default(),
            trace,
        })
    }
    pub(crate) fn with_coarse_jobs(mut self, limit: usize) -> Self {
        self.coarse_job_limit = limit;
        self
    }

    pub(crate) fn with_edit_capture_budget(mut self, micros: NonZeroU64) -> Self {
        self.edit_capture_budget_us = micros;
        self
    }

    pub(crate) fn with_residency_budget(mut self, micros: NonZeroU64) -> Self {
        self.residency_budget = Duration::from_micros(micros.get());
        self
    }

    pub(crate) fn with_overview_stall_timeout(mut self, millis: NonZeroU64) -> Self {
        self.overview
            .set_stall_timeout(Duration::from_millis(millis.get()));
        self
    }

    pub(crate) fn with_appearance(
        mut self,
        colors: BTreeMap<u16, [f32; 3]>,
        grass: Option<crate::config::TerrainGrass>,
    ) -> Self {
        let grass = grass.filter(|grass| grass.strength > 0.0);
        if !colors.is_empty() || grass.is_some() {
            self.appearance = Some(Arc::new(TerrainAppearance {
                colors: colors
                    .into_iter()
                    .map(|(id, [r, g, b])| (id, Color::srgb(r, g, b).to_linear().to_f32_array()))
                    .collect(),
                grass,
            }));
        }
        self
    }

    pub(crate) fn update_duration(&self) -> Duration {
        self.update_duration
    }

    pub(crate) fn flight_coverage(&self, space: &str, position: Vec3) -> Option<(usize, usize)> {
        let room = self.rooms.get(space)?;
        let (required, confirmed) = room.coverage(position.xz());
        Some((
            required,
            if room.allowed && !room.failed {
                confirmed
            } else {
                0
            },
        ))
    }

    pub(crate) fn startup_coverage(&self, space: &str, held_eye: Vec3) -> StartupTerrainCoverage {
        let Some(room) = self.rooms.get(space) else {
            return StartupTerrainCoverage::default();
        };
        let eye = held_eye.xz();
        let (near_required, near_confirmed) = room.coverage(eye);
        let center = room.source.center(eye);
        let near_failed = room.failed
            || room
                .failed_coarse
                .iter()
                .any(|&p| !room.source.local() || in_radius(p, center, 1));
        let main_room = room.main && room.eye.is_some_and(|p| room.source.center(p) == center);
        let overview = self.overview.startup_coverage(space, room, center);
        StartupTerrainCoverage {
            ready: main_room
                && room.allowed
                && !near_failed
                && near_required != 0
                && near_confirmed == near_required
                && overview.ready(),
            main_room,
            near_allowed: room.allowed,
            near_failed,
            near_required,
            near_confirmed,
            overview,
        }
    }

    pub(crate) fn covered_at(&self, space: &str, root: Entity, position: Vec3) -> bool {
        self.rooms.get(space).is_some_and(|r| r.root == root)
            && self
                .flight_coverage(space, position)
                .is_some_and(|(need, have)| need == have)
    }

    pub(crate) fn request_steps(
        &mut self,
        source: (&str, Vec3),
        destination: Option<(&str, Vec3)>,
        direct_step: Option<Vec2>,
    ) {
        if self.coarse_job_limit > 1 {
            let heading = direct_step
                .filter(|delta| destination.is_none() && delta.is_finite() && *delta != Vec2::ZERO)
                .and_then(|delta| {
                    let room = self.rooms.get(source.0)?;
                    if !room.main || !room.source.local() || !room.source.is_cooked() {
                        return None;
                    }
                    let sign = |axis| i32::from(axis > 0.) - i32::from(axis < 0.);
                    Some(PrefetchHeading {
                        root: room.root,
                        step: [sign(delta.x), sign(delta.y)],
                        frame: self.frame + 1,
                    })
                });
            let identity = |h: &PrefetchHeading| (h.root, h.step);
            self.needs_work |=
                self.prefetch_heading.as_ref().map(identity) != heading.as_ref().map(identity);
            self.prefetch_heading = heading;
        }
        for (name, room) in &mut self.rooms {
            if !room.source.local() {
                continue;
            }
            room.direct_overview_step = direct_step
                .filter(|delta| {
                    room.main
                        && name.as_ref() == source.0
                        && destination.is_none()
                        && delta.is_finite()
                        && *delta != Vec2::ZERO
                })
                .map(|delta| DirectOverviewStep {
                    frame: self.frame + 1,
                    proposed: source.1.xz(),
                    delta,
                });
            let target = [Some(source), destination]
                .into_iter()
                .flatten()
                .find(|(space, _)| *space == name.as_ref())
                .map(|(_, eye)| room.source.center(eye.xz()))
                .filter(|&cell| !room.eye.is_some_and(|eye| cell == room.source.center(eye)));
            if room.target != target {
                room.target = target;
                self.admission_dirty = true;
                self.needs_work = true;
            }
        }
    }

    fn begin_update(&mut self) {
        self.frame += 1;
        if self
            .prefetch_heading
            .as_ref()
            .is_some_and(|h| h.frame != self.frame)
        {
            self.prefetch_heading = None;
            self.needs_work = true;
        }
    }

    /// Keep the next core inside the current prefetch window even after a long frame.
    pub(crate) fn limit_step(&self, space: &str, from: Vec3, to: Vec3) -> Vec3 {
        let Some(room) = self.rooms.get(space).filter(|r| r.source.local()) else {
            return to;
        };
        let from_cell = room.source.center(from.xz());
        let to_cell = room.source.center(to.xz());
        if in_radius(to_cell, from_cell, 1) {
            return to;
        }
        let delta = to - from;
        let width = room.source.layout.spacing * mundus_world::TerrainLayout::PAGE_CELLS as f32;
        let step = delta * (width / delta.xz().abs().max_element()).min(1.);
        let next = from + step;
        if in_radius(room.source.center(next.xz()), from_cell, 1) {
            next
        } else {
            from + step * 0.5
        }
    }

    pub fn counts(&self, space: &str) -> (usize, usize) {
        self.rooms.get(space).map_or((0, 0), |r| {
            (
                r.pages.len(),
                r.pages.values().filter(|p| p.fine.is_some()).count(),
            )
        })
    }
    pub fn level(&self, space: &str, coord: [u32; 2]) -> Option<TerrainLod> {
        Some(if self.rooms.get(space)?.page(coord)?.fine.is_some() {
            TerrainLod::Fine
        } else {
            TerrainLod::Coarse
        })
    }
    pub fn held_page(&self, space: &str, coord: [u32; 2]) -> bool {
        self.rooms
            .get(space)
            .and_then(|r| r.page(coord))
            .is_some_and(|p| p.held)
    }
    pub fn settled(&self) -> bool {
        self.job.is_none()
            && self.coarse_jobs.is_empty()
            && self.retired.is_empty()
            && self.overview.settled()
            && !self.rooms.values().any(|r| {
                r.edits.phase == EditPhase::Building || r.live.phase == EditPhase::Building
            })
    }

    pub(crate) fn spawn_capture_ready(&self, space: &str, eye: Vec3) -> bool {
        // Coarse ownership is enough for movement, but grass belongs to the
        // visible fine draw and is published with its GPU-confirmed buffers.
        self.settled()
            && self.rooms.get(space).is_some_and(|room| {
                room.page(room.source.center(eye.xz()))
                    .is_some_and(|page| page.visible && page.fine.is_some())
            })
            && self.startup_coverage(space, eye).ready
    }

    pub fn binding(&self, space: &str, coord: [u32; 2]) -> Option<(Entity, AssetId<Mesh>)> {
        let p = self.rooms.get(space)?.page(coord)?;
        let a = p.fine.as_ref().map_or(&p.coarse, |f| &f.allocation);
        Some((p.entity, a.buffers.surface.mesh.id()))
    }
    pub fn grass(&self, space: &str) -> (usize, usize, usize) {
        self.rooms
            .get(space)
            .into_iter()
            .flat_map(|r| r.pages.values())
            .filter_map(|p| p.fine.as_ref())
            .map(|f| f.allocation.buffers.counts)
            .fold((0, 0, 0), |(c, b, m), n| {
                (c + n.candidates, b + n.blades, m + n.meshes)
            })
    }
    pub fn flush(&mut self) -> io::Result<()> {
        if let Some(trace) = &mut self.live_trace {
            trace.flush()?;
        }
        self.overview.flush()?;
        if let Some(trace) = &mut self.trace {
            trace.flush()?
        }
        Ok(())
    }
    fn radius(&self) -> f32 {
        self.radius_override.unwrap_or(self.detail_radius_meters)
    }
    fn note(
        &mut self,
        event: &str,
        r: &Request,
        id: Option<AssetId<Mesh>>,
        read: u64,
        counts: GrassCounts,
    ) -> io::Result<()> {
        if let Some(out) = &mut self.trace {
            let lod = match r.lod {
                TerrainLod::Coarse => "coarse",
                TerrainLod::Fine => "fine",
            };
            writeln!(
                out,
                "{},{event},{},{},{},{lod},{},{},{},{},{read},{},{},{},{},{},0,{},{},{},{},{},{}",
                self.frame,
                r.space,
                r.coord[0],
                r.coord[1],
                r.revision,
                r.generation,
                r.view,
                r.cost.logical,
                self.reserved,
                self.budgets.gpu_bytes,
                self.budgets.read_bytes,
                id.map(handle_text).unwrap_or_default(),
                counts.blades,
                r.cost.logical,
                r.cost.read,
                r.cost.gpu,
                counts.candidates,
                counts.meshes,
                r.edit_epoch
            )?;
        }
        Ok(())
    }
    fn retire(&mut self, a: Allocation, event: &str) -> io::Result<()> {
        let id = a.buffers.surface.mesh.id();
        let counts = a.buffers.counts;
        let ids = std::iter::once(id)
            .chain(a.buffers.grass.iter().map(|(g, _)| g.mesh.id()))
            .collect();
        self.note(event, &a.request, Some(id), 0, counts)?;
        self.retired.push(Retired {
            compact: a.buffers.surface.compact_ids(),
            request: a.request,
            ids,
            counts,
        });
        Ok(())
    }
    fn sync_rooms(
        &mut self,
        stream: &Stream,
        pilot: &Pilot,
        surface: &Surface,
        materials: &mut Assets<StandardMaterial>,
    ) -> io::Result<()> {
        let gone: Vec<_> = self
            .rooms
            .iter()
            .filter(|(name, r)| {
                !stream
                    .terrain_rooms()
                    .any(|(s, root, _, _)| s == name.as_ref() && root == r.root)
            })
            .map(|(s, _)| s.clone())
            .collect();
        if !gone.is_empty() {
            self.admission_dirty = true;
            self.needs_work = true;
            self.grass_materials
                .retain(|_, handle| handle.strong_count() > 0);
            self.fading_blade_materials
                .retain(|_, handle| handle.strong_count() > 0);
        }
        for name in gone {
            self.cancel_live(&name)?;
            let room = self.rooms.remove(&name).expect("removed room");
            if let Some(bootstrap) = room.bootstrap {
                for a in bootstrap.into_allocations() {
                    self.retire(a, "discard")?;
                }
            }
            for (_, a) in room.edits.staged {
                self.retire(a, "discard")?;
            }
            for page in room.pages.into_values() {
                self.retire(page.coarse, "retire")?;
                if let Some(f) = page.fine {
                    self.retire(f.allocation, "retire")?
                }
            }
        }
        for (name, root, revision, source) in stream.terrain_rooms() {
            if !self.rooms.contains_key(name) {
                self.admission_dirty = true;
                self.needs_work = true;
                self.rooms.insert(
                    Arc::from(name),
                    Room {
                        live: default(),
                        near_changed: true,
                        root,
                        revision,
                        source: source.clone(),
                        appearance: self.appearance.clone(),
                        material: self.grass_surface.as_ref().map_or_else(
                            || {
                                SurfaceMaterial::Standard(materials.add(StandardMaterial {
                                    perceptual_roughness: 0.85,
                                    ..default()
                                }))
                            },
                            |grass| SurfaceMaterial::Grass(grass.material.clone()),
                        ),
                        pages: BTreeMap::new(),
                        failed_coarse: default(),
                        target: None,
                        cores: default(),
                        detail_visible: false,
                        eye: None,
                        direct_overview_step: None,
                        main: false,
                        allowed: false,
                        failed: false,
                        ready: false,
                        edits: default(),
                        bootstrap: (source.is_editor() && !source.local()).then(Bootstrap::default),
                    },
                );
            }
            let room = self.rooms.get_mut(name).expect("registered room");
            let before = (room.main, room.eye, room.ready, room.detail_visible);
            room.main = name == pilot.space;
            let view = if room.main {
                Some(Vec3::from_array(pilot.pose.translation))
            } else {
                surface
                    .terrain_eye
                    .as_ref()
                    .filter(|(s, _)| s == name)
                    .map(|(_, eye)| *eye)
            };
            room.eye = view.map(|v| v.xz());
            self.admission_dirty |= before.0 != room.main
                || (room.source.local()
                    && before.1 != room.eye
                    && before.1.map(|eye| room.source.center(eye))
                        != room.eye.map(|eye| room.source.center(eye)));
            if before.0 != room.main
                || room
                    .target
                    .is_some_and(|c| room.eye.is_some_and(|eye| room.source.center(eye) == c))
            {
                room.target = None;
            }
            room.detail_visible = room.main
                || (surface.active
                    && surface
                        .texture_view
                        .as_ref()
                        .is_some_and(|(s, v)| s == name && !v.prefetch));
            room.ready = stream.ready(name);
            self.needs_work |= before != (room.main, room.eye, room.ready, room.detail_visible);
        }
        if std::mem::take(&mut self.admission_dirty) {
            self.admit_views(&pilot.space)?;
        }
        Ok(())
    }

    fn admit_views(&mut self, main: &str) -> io::Result<()> {
        let budget = u128::from(self.budgets.gpu_bytes - self.shared_grass_bytes);
        let main_bytes = self
            .rooms
            .get(main)
            .map_or(0, |r| r.requested_cores(budget).bytes(&r.source));
        for (name, room) in &mut self.rooms {
            let available = if room.main {
                budget
            } else {
                budget.saturating_sub(main_bytes)
            };
            let cores = room.requested_cores(available);
            let bytes = cores.bytes(&room.source);
            let allowed = bytes <= available && room.source.coarse_read <= self.budgets.read_bytes;
            if (cores, allowed) != (room.cores, room.allowed) {
                room.cores = cores;
                room.allowed = allowed;
                self.needs_work = true;
            }
            if !room.failed_coarse.is_empty() {
                let mut failed = std::mem::take(&mut room.failed_coarse);
                failed.retain(|coord| room.wants_coarse(*coord));
                room.failed_coarse = failed;
            }
            if room.main && !allowed {
                return Err(io::Error::other(format!(
                    "terrain {name} coarse coverage requires {bytes} GPU bytes and a {} byte read; budgets {} and {}",
                    room.source.coarse_read, self.budgets.gpu_bytes, self.budgets.read_bytes
                )));
            }
        }
        Ok(())
    }
    fn downgrade(
        &mut self,
        space: &str,
        index: usize,
        stream: &mut Stream,
        commands: &mut Commands,
    ) -> io::Result<()> {
        let page = self
            .rooms
            .get_mut(space)
            .expect("current room")
            .pages
            .get_mut(&index)
            .expect("resident page");
        let detail = page.fine.take().expect("active detail");
        for entity in detail.grass_entities {
            commands.entity(entity).despawn();
        }
        page.coarse.buffers.surface.bind_compact(
            &mut page.compact_entity,
            page.entity,
            stream.layers(space),
            commands,
        );
        let mesh = &page.coarse.buffers.surface.mesh;
        commands.entity(page.entity).insert(Mesh3d(mesh.clone()));
        if page.visible {
            stream.bind_terrain_lod(space, page.entity, mesh.id());
        }
        let r = page.coarse.request.clone();
        let id = mesh.id();
        self.retire(detail.allocation, "retire")?;
        self.note("downgrade", &r, Some(id), 0, GrassCounts::default())
    }
    fn next_resident_page(&self, after: Option<&ResidentPage>) -> Option<ResidentPage> {
        if let Some((name, index)) = after
            && let Some(room) = self.rooms.get(name)
            && !room.withdraws_terrain_as_room()
            && let Some((&next, _)) = room.pages.range((Excluded(index), Unbounded)).next()
        {
            return Some((name.clone(), next));
        }
        let start = after.map_or(Unbounded, |(name, _)| Excluded(name));
        self.rooms
            .range::<Arc<str>, _>((start, Unbounded))
            .filter(|(_, room)| !room.withdraws_terrain_as_room())
            .find_map(|(name, room)| Some((name.clone(), *room.pages.first_key_value()?.0)))
    }

    fn withdraw_editor_terrain(
        &mut self,
        budget: &mut FrameBudget<impl FnMut() -> Instant>,
        stream: &mut Stream,
        commands: &mut Commands,
    ) -> io::Result<()> {
        let suspended: Vec<_> = self
            .rooms
            .iter()
            .filter(|(_, room)| {
                !room.allowed
                    && (!room.edits.staged.is_empty()
                        || room
                            .bootstrap
                            .as_ref()
                            .is_some_and(Bootstrap::has_allocations)
                        || (room.withdraws_terrain_as_room() && !room.pages.is_empty()))
            })
            .map(|(name, _)| name.clone())
            .collect();
        for name in suspended {
            let Some(result) =
                budget.run(|| Some(self.withdraw_suspended_room(&name, stream, commands)))
            else {
                self.needs_work = true;
                break;
            };
            result?;
        }
        Ok(())
    }

    fn withdraw_suspended_room(
        &mut self,
        name: &str,
        stream: &mut Stream,
        commands: &mut Commands,
    ) -> io::Result<()> {
        self.release_staged(name)?;
        let room = self.rooms.get_mut(name).expect("suspended room");
        if let Some(bootstrap) = &mut room.bootstrap {
            for allocation in std::mem::take(bootstrap).into_allocations() {
                self.retire(allocation, "discard")?;
            }
        }
        let room = self.rooms.get_mut(name).expect("suspended room");
        // A whole non-local authoring room and its staged edits withdraw together.
        if room.withdraws_terrain_as_room() && !room.pages.is_empty() {
            room.bootstrap = Some(default());
            for page in std::mem::take(&mut room.pages).into_values() {
                self.evict(name, page, stream, commands)?;
            }
        }
        Ok(())
    }

    fn reconcile(
        &mut self,
        budget: &mut FrameBudget<impl FnMut() -> Instant>,
        stream: &mut Stream,
        commands: &mut Commands,
    ) -> io::Result<()> {
        if !self.residency_scan.pending() {
            return Ok(());
        }
        while self.retired.len() < RETIREMENT_BACKLOG {
            let Some(step) = budget.run(|| Some(self.reconcile_page(stream, commands))) else {
                break;
            };
            if !step? {
                break;
            }
        }
        Ok(())
    }

    fn reconcile_page(&mut self, stream: &mut Stream, commands: &mut Commands) -> io::Result<bool> {
        if self.residency_scan.after.is_none() {
            self.residency_scan.requested = false;
        }
        let Some((name, index)) = self.next_resident_page(self.residency_scan.after.as_ref())
        else {
            self.residency_scan.after = None;
            return Ok(false);
        };
        let radius = self.radius();
        let room = &self.rooms[&name];
        let page = &room.pages[&index];
        let coord = page.coarse.request.coord;
        if (!room.main && !room.allowed) || !room.wants_coarse(coord) {
            if !self.has_evict_space(room, page) {
                self.residency_scan.requested = true;
                return Ok(false);
            }
            self.evict_page(&name, index, stream, commands)?;
            self.needs_work = true;
        } else if !room.allowed || room.distance(coord) > radius {
            if page.fine.is_some() {
                self.downgrade(&name, index, stream, commands)?;
                self.needs_work = true;
            } else {
                let page = self
                    .rooms
                    .get_mut(&name)
                    .unwrap()
                    .pages
                    .get_mut(&index)
                    .unwrap();
                page.held = false;
                page.failed = false;
            }
        }
        self.residency_scan.after = Some((name, index));
        Ok(true)
    }

    fn has_evict_space(&self, room: &Room, page: &Draw) -> bool {
        let count = 1
            + usize::from(page.fine.is_some())
            + usize::from(room.edits.staged.contains_key(&page.coarse.request.coord));
        count <= RETIREMENT_BACKLOG.saturating_sub(self.retired.len())
    }

    fn evict_page(
        &mut self,
        name: &str,
        index: usize,
        stream: &mut Stream,
        commands: &mut Commands,
    ) -> io::Result<()> {
        let page = self
            .rooms
            .get_mut(name)
            .expect("current room")
            .pages
            .remove(&index)
            .expect("resident page");
        self.evict(name, page, stream, commands)
    }

    fn evict(
        &mut self,
        name: &str,
        page: Draw,
        stream: &mut Stream,
        commands: &mut Commands,
    ) -> io::Result<()> {
        self.forget_edit_page(name, page.coarse.request.coord)?;
        self.rooms
            .get_mut(name)
            .expect("evicting room")
            .near_changed = true;
        stream.unbind_coarse(name, page.entity);
        commands.entity(page.entity).despawn();
        if let Some(f) = page.fine {
            self.retire(f.allocation, "retire")?;
        }
        self.retire(page.coarse, "retire")?;
        Ok(())
    }
    fn attach(
        &mut self,
        a: Allocation,
        stream: &mut Stream,
        commands: &mut Commands,
    ) -> io::Result<()> {
        let r = a.request.clone();
        let room = self.rooms.get_mut(&r.space).expect("current room");
        let layers = stream.layers(&r.space);
        let mesh = &a.buffers.surface.mesh;
        let id = mesh.id();
        let counts = a.buffers.counts;
        match r.lod {
            TerrainLod::Coarse => {
                room.near_changed = true;
                let [min, max] = room.source.layout.page_bounds(r.coord).expect("valid page");
                let aabb = Aabb::from_min_max(
                    Vec3::new(min[0], room.source.bounds.min[1], min[1]),
                    Vec3::new(max[0], room.source.bounds.max[1], max[1]),
                );
                let mut entity = commands.spawn((
                    ChildOf(room.root),
                    Mesh3d(mesh.clone()),
                    Transform::IDENTITY,
                    layers.clone(),
                    aabb,
                ));
                room.material.insert(&mut entity);
                let entity = entity.id();
                if stream.bind_coarse(&r.space, entity, id, room.material.id()) {
                    commands.entity(entity).insert(NoFrustumCulling);
                }
                let mut compact_entity = None;
                a.buffers
                    .surface
                    .bind_compact(&mut compact_entity, entity, layers, commands);
                room.pages.insert(
                    room.source.index(r.coord).expect("valid page"),
                    Draw {
                        compact_entity,
                        visible: true,
                        coarse: a,
                        fine: None,
                        entity,
                        fine_demand: None,
                        bounds: [min.into(), max.into()],
                        held: false,
                        failed: false,
                    },
                );
            }
            TerrainLod::Fine => {
                let i = room.source.index(r.coord).expect("valid page");
                let p = room.pages.get_mut(&i).expect("resident page");
                a.buffers.surface.bind_compact(
                    &mut p.compact_entity,
                    p.entity,
                    layers.clone(),
                    commands,
                );
                commands.entity(p.entity).insert(Mesh3d(mesh.clone()));
                if p.visible {
                    stream.bind_terrain_lod(&r.space, p.entity, id);
                }
                let grass_entities = a
                    .buffers
                    .grass
                    .iter()
                    .map(|(g, mat)| {
                        let mut entity = commands.spawn((
                            ChildOf(p.entity),
                            Mesh3d(g.mesh.clone()),
                            Transform::IDENTITY,
                            layers.clone(),
                        ));
                        mat.insert(&mut entity);
                        entity.id()
                    })
                    .collect();
                let replaced = p.fine.replace(Fine {
                    allocation: a,
                    grass_entities,
                });
                p.held = false;
                self.coarse_recovery = None;
                if let Some(old) = replaced {
                    for entity in old.grass_entities {
                        commands.entity(entity).despawn();
                    }
                    self.retire(old.allocation, "retire")?;
                }
            }
        }
        self.note("attach", &r, Some(id), 0, counts)
    }
    fn fail_request(&mut self, r: &Request, error: &str) -> io::Result<()> {
        warn!("terrain {} {:?} {:?}: {error}", r.space, r.coord, r.lod);
        if r.edit_epoch != 0 {
            if self.rooms[&r.space].source.local() {
                self.rooms.get_mut(&r.space).unwrap().live.phase = EditPhase::Failed;
                return Ok(());
            }
            return self.fail_edit(&r.space);
        }
        let room = self.rooms.get_mut(&r.space).expect("admitted room");
        if r.lod == TerrainLod::Fine {
            let i = room.source.index(r.coord).expect("current coordinate");
            room.pages.get_mut(&i).expect("current page").failed = true;
        } else if room.source.local()
            && (!room.main || !room.cores.first.is_some_and(|c| in_radius(r.coord, c, 1)))
        {
            // A corrupt future page holds steps requiring it. Other directions
            // and the current confirmed view stay available. Leaving its window
            // allows a fresh read when the page is demanded again.
            room.failed_coarse.insert(r.coord);
        } else {
            room.failed = true;
            if room.main {
                return Err(io::Error::other(error.to_owned()));
            }
        }
        Ok(())
    }

    fn wants_job(&self, job: &Job) -> bool {
        let r = &job.request;
        self.rooms.get(&r.space).is_some_and(|room| {
            room.wants(r, self.radius())
                && (!job.directional
                    || room.cores.contains(r.coord)
                    || self
                        .prefetch_core(room)
                        .is_some_and(|(_, next)| in_radius(r.coord, next, 1)))
        })
    }

    fn reject_upload(&mut self, job: Job, error: &str) -> io::Result<()> {
        let active = !job.stale && self.wants_job(&job);
        let Stage::Uploading { buffers, .. } = job.stage else {
            unreachable!()
        };
        let r = job.request;
        let outcome = if active {
            self.fail_request(&r, error)
        } else {
            self.record_discard(&r);
            Ok(())
        };
        self.needs_work = true;
        self.retire(
            Allocation {
                request: r,
                buffers,
            },
            if active { "failed" } else { "discard" },
        )?;
        outcome
    }

    fn poll(
        &mut self,
        stream: &mut Stream,
        pages: &mut PageAssets,
        materials: &mut Assets<StandardMaterial>,
        mut fading_blades: Option<&mut Assets<grass::FadingBladeMaterial>>,
        commands: &mut Commands,
    ) -> io::Result<()> {
        if let Some(job) = self.job.take() {
            self.job = self.poll_job(
                job,
                stream,
                pages,
                materials,
                fading_blades.as_deref_mut(),
                commands,
            )?;
        }
        for _ in 0..self.coarse_jobs.len() {
            let job = self.coarse_jobs.pop_front().expect("bounded coarse job");
            if let Some(job) = self.poll_job(
                job,
                stream,
                pages,
                materials,
                fading_blades.as_deref_mut(),
                commands,
            )? {
                self.coarse_jobs.push_back(job);
            }
        }
        Ok(())
    }

    fn poll_job(
        &mut self,
        mut job: Job,
        stream: &mut Stream,
        pages: &mut PageAssets,
        materials: &mut Assets<StandardMaterial>,
        fading_blades: Option<&mut Assets<grass::FadingBladeMaterial>>,
        commands: &mut Commands,
    ) -> io::Result<Option<Job>> {
        job.stale |= !self.wants_job(&job);
        let r = &mut job.request;
        match &mut job.stage {
            Stage::Reading(task) => {
                if let Some((result, read)) = block_on(poll_once(task)) {
                    self.note("read", r, None, read, GrassCounts::default())?;
                    if job.stale {
                        self.record_discard(r);
                        self.reserved -= r.cost.gpu;
                        self.note("discard", r, None, 0, GrassCounts::default())?;
                        return Ok(None);
                    }
                    let built = match result {
                        Ok(b) => b,
                        Err(e) => {
                            self.reserved -= r.cost.gpu;
                            self.fail_request(r, &e)?;
                            self.note("failed", r, None, 0, GrassCounts::default())?;
                            return Ok(None);
                        }
                    };
                    self.reserved -= r.cost.gpu - built.bytes;
                    r.cost.gpu = built.bytes;
                    if built.counts.unrepresentable > 0 {
                        warn!(
                            "terrain {} {:?}: skipped {} unrepresentable grass blades",
                            r.space, r.coord, built.counts.unrepresentable
                        );
                    }
                    let mut fading_blades = self.rooms[&r.space]
                        .source
                        .blade_fade()
                        .filter(|_| r.lod == TerrainLod::Fine)
                        .map(|range| {
                            fading_blades.map(|assets| (range, assets)).ok_or_else(|| {
                                io::Error::other("missing opt-in grass fade material assets")
                            })
                        })
                        .transpose()?;
                    job.stage = Stage::Uploading {
                        buffers: Uploaded {
                            surface: pages.surface(built.mesh, built.compact)?,
                            grass: built
                                .grass
                                .into_iter()
                                .map(|(m, mat)| {
                                    let [r, g, b, a] =
                                        mat.base_color.to_srgba().to_f32_array().map(f32::to_bits);
                                    let material = if let Some(([start, end], assets)) =
                                        &mut fading_blades
                                    {
                                        SurfaceMaterial::FadingBlades(crate::stream::shared_asset(
                                            &mut self.fading_blade_materials,
                                            [r, g, b, a, start.to_bits(), end.to_bits()],
                                            *assets,
                                            || bevy::pbr::ExtendedMaterial {
                                                base: mat,
                                                extension: grass::BladeFade {
                                                    limits: Vec4::new(*start, *end, 0.0, 0.0),
                                                },
                                            },
                                        ))
                                    } else {
                                        SurfaceMaterial::Standard(crate::stream::shared_asset(
                                            &mut self.grass_materials,
                                            [r, g, b, a],
                                            materials,
                                            || mat,
                                        ))
                                    };
                                    (Buffer::new(m, pages.meshes), material)
                                })
                                .collect(),
                            counts: built.counts,
                        },
                        ready: false,
                    };
                }
            }
            Stage::Uploading { ready, .. } if *ready => {
                let Stage::Uploading { buffers, .. } = job.stage else {
                    unreachable!()
                };
                let a = Allocation {
                    request: job.request,
                    buffers,
                };
                if job.stale {
                    self.record_discard(&a.request);
                    self.retire(a, "discard")
                } else if a.request.edit_epoch != 0 && self.rooms[&a.request.space].source.local() {
                    let room = self.rooms.get_mut(&a.request.space).unwrap();
                    room.live.staged.insert(a.request.coord, a);
                    Ok(())
                } else if a.request.edit_epoch != 0 {
                    self.stage_edit(a, stream, commands)
                } else if self.rooms[&a.request.space].bootstrap.is_some() {
                    self.stage_bootstrap(a, stream, commands)
                } else {
                    self.attach(a, stream, commands)
                }?;
                return Ok(None);
            }
            Stage::Uploading { .. } => {}
        }
        Ok(Some(job))
    }

    fn observe_job(
        &mut self,
        mut job: Job,
        meshes: &RenderAssets<RenderMesh>,
        allocator: &MeshAllocator,
        gpu: &compact::Gpu,
    ) -> io::Result<Option<Job>> {
        if let Stage::Uploading { buffers, ready } = &mut job.stage
            && !*ready
        {
            match buffers.confirmed(meshes, allocator, gpu) {
                Ok(true) => {
                    *ready = true;
                    if let Some(ids) = buffers.surface.compact_ids() {
                        ids.note("gpu_ready", buffers.surface.mesh.id());
                    }
                    self.note(
                        "gpu_ready",
                        &job.request,
                        Some(buffers.surface.mesh.id()),
                        0,
                        buffers.counts,
                    )?;
                }
                Ok(false) => {}
                Err(error) => {
                    self.reject_upload(job, &error)?;
                    return Ok(None);
                }
            }
        }
        Ok(Some(job))
    }
    fn start(&mut self, r: Request, editor: Option<&Editor>) -> io::Result<()> {
        self.reserved += r.cost.gpu;
        let room = &self.rooms[&r.space];
        let snapshot = editor.map(|editor| {
            room.capture(editor, &r.space, live::Product::Near(r.coord, r.lod), true)
        });
        self.start_snapshot(r, snapshot)
    }
    fn start_snapshot(
        &mut self,
        r: Request,
        snapshot: Option<Result<Arc<mundus_world::TerrainGeometrySnapshot>, String>>,
    ) -> io::Result<()> {
        self.job = Some(self.spawn_job(r, snapshot)?);
        Ok(())
    }

    fn spawn_job(
        &mut self,
        mut r: Request,
        snapshot: Option<Result<Arc<mundus_world::TerrainGeometrySnapshot>, String>>,
    ) -> io::Result<Job> {
        self.generation += 1;
        r.generation = self.generation;
        r.digest = snapshot
            .as_ref()
            .and_then(|s| s.as_ref().ok())
            .map(|s| s.source_hash());
        let room = &self.rooms[&r.space];
        let source = room.source.clone();
        let appearance = room.appearance.clone();
        let (vfs, delay, request) = (self.vfs.clone(), self.delay, r.clone());
        let task = IoTaskPool::get().spawn(async move {
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
            source.build(vfs, &request, snapshot, appearance.as_deref())
        });
        self.note("request", &r, None, 0, GrassCounts::default())?;
        Ok(Job {
            request: r,
            stale: false,
            directional: false,
            stage: Stage::Reading(task),
        })
    }
    fn allows_parallel_coarse(&self, editor: Option<&Editor>) -> bool {
        self.coarse_job_limit > 1
            && editor.is_none()
            && self
                .rooms
                .values()
                .all(|room| room.source.local() && room.source.is_cooked() && !room.edits.pending())
            && self.job.as_ref().is_none_or(|job| {
                let request = &job.request;
                request.edit_epoch == 0
                    && self.rooms.get(&request.space).is_some_and(|room| {
                        room.root == request.root && room.revision == request.revision
                    })
            })
    }

    fn coarse_available(&self, room: &Room, coord: Cell) -> bool {
        room.missing_coarse(coord)
            && !self
                .job
                .iter()
                .chain(&self.coarse_jobs)
                .any(|job| job.request.root == room.root && job.request.coord == coord)
    }

    fn prefetch_core(&self, room: &Room) -> Option<(Cell, Cell)> {
        let h = self.prefetch_heading.as_ref()?;
        if !room.main || room.root != h.root {
            return None;
        }
        let center = room.source.center(room.eye?);
        let counts = room.source.layout.page_counts();
        let next = std::array::from_fn(|i| {
            center[i]
                .saturating_add_signed(h.step[i])
                .min(counts[i] - 1)
        });
        (center != next).then_some((center, next))
    }

    fn next_directional_coarse(&self, order: &[Arc<str>]) -> Option<Request> {
        let name = order.first()?;
        let room = &self.rooms[name];
        if !room.allowed || room.failed {
            return None;
        }
        let (center, next) = self.prefetch_core(room)?;
        let coord = room.source.window(next, 1).find(|&coord| {
            !in_radius(coord, center, 1)
                && in_radius(coord, center, 2)
                && !room.cores.contains(coord)
                && self.coarse_available(room, coord)
        })?;
        let mut request = Request::coarse(name, room, coord);
        request.view = "main_directional";
        Some(request)
    }

    fn next_mandatory_coarse(&self, order: &[Arc<str>]) -> Option<Request> {
        order.iter().find_map(|name| {
            let room = &self.rooms[name];
            if !room.allowed || room.failed {
                return None;
            }
            let coord = room
                .cores
                .coords(&room.source)
                .find(|&coord| self.coarse_available(room, coord))?;
            Some(Request::coarse(name, room, coord))
        })
    }

    fn schedule_parallel_coarse(
        &mut self,
        order: &[Arc<str>],
        slots: usize,
        budget: &mut FrameBudget<impl FnMut() -> Instant>,
        recovery: &mut Option<CoarseRecovery>,
        stream: &mut Stream,
        commands: &mut Commands,
    ) -> io::Result<bool> {
        let reading = self
            .job
            .iter()
            .chain(&self.coarse_jobs)
            .filter(|job| matches!(job.stage, Stage::Reading(_)))
            .map(|job| job.request.cost.read)
            .sum::<u64>();
        let mut free_read = self.budgets.read_bytes - reading;
        while self.coarse_jobs.len() < slots {
            let (request, directional) = if let Some(request) = self.next_mandatory_coarse(order) {
                (request, false)
            } else if self.coarse_jobs.len() + 1 < slots
                && let Some(request) = self.next_directional_coarse(order)
            {
                // Leave one slot and one page's read/GPU headroom for a new mandatory step.
                (request, true)
            } else {
                return Ok(!self.coarse_jobs.is_empty());
            };
            let cost = request.cost;
            if directional {
                let (spare_read, spare_gpu) = self.largest_coarse_cost();
                if cost.gpu > self.device_limit
                    || cost.read > free_read.saturating_sub(spare_read)
                    || cost.gpu > (self.budgets.gpu_bytes - self.reserved).saturating_sub(spare_gpu)
                {
                    return Ok(!self.coarse_jobs.is_empty());
                }
            }
            if cost.gpu > self.device_limit {
                return Err(io::Error::other(
                    "terrain page exceeds adapter buffer limit",
                ));
            }
            if cost.read > free_read {
                return Ok(true);
            }
            if cost.gpu > self.budgets.gpu_bytes - self.reserved {
                self.make_coarse_space(cost.gpu, recovery.take(), budget, stream, commands)?;
                return Ok(true);
            }
            free_read -= cost.read;
            self.reserved += cost.gpu;
            let mut job = self.spawn_job(request, None)?;
            job.directional = directional;
            self.coarse_jobs.push_back(job);
        }
        Ok(true)
    }

    fn largest_coarse_cost(&self) -> (u64, u64) {
        self.rooms
            .values()
            .filter(|room| room.allowed && !room.failed)
            .fold((0_u64, 0_u64), |(read, gpu), room| {
                (
                    read.max(room.source.coarse_read),
                    gpu.max(room.source.coarse_gpu),
                )
            })
    }

    fn coarse_headroom(&self) -> (u64, u64) {
        let (read, gpu) = self.largest_coarse_cost();
        let limit = self.coarse_job_limit as u64;
        (read.saturating_mul(limit), gpu.saturating_mul(limit))
    }

    fn schedule(
        &mut self,
        budget: &mut FrameBudget<impl FnMut() -> Instant>,
        stream: &mut Stream,
        commands: &mut Commands,
        editor: Option<&Editor>,
    ) -> io::Result<()> {
        let mut recovery = self.coarse_recovery.take();
        let parallel = self.allows_parallel_coarse(editor);
        if self.device_limit == 0
            || self.retired.len() >= RETIREMENT_BACKLOG
            || (!parallel && (self.job.is_some() || !self.coarse_jobs.is_empty()))
        {
            return Ok(());
        }
        if self.rooms.values().any(|r| r.live.waiting_near()) {
            return Ok(());
        }
        let radius = self.radius();
        let mut order: Vec<_> = self.rooms.keys().cloned().collect();
        order.sort_by_key(|name| !self.rooms[name].main);
        if parallel {
            let serial_coarse = self
                .job
                .as_ref()
                .is_some_and(|job| job.request.lod == TerrainLod::Coarse);
            let coarse_slots = self.coarse_job_limit - usize::from(serial_coarse);
            let retirement_slots =
                RETIREMENT_BACKLOG - self.retired.len() - usize::from(self.job.is_some());
            let slots = coarse_slots.min(retirement_slots);
            if self.schedule_parallel_coarse(
                &order,
                slots,
                budget,
                &mut recovery,
                stream,
                commands,
            )? || self.job.is_some()
            {
                return Ok(());
            }
        }
        if self.rooms.values().any(|room| room.edits.pending()) {
            order.sort_by_key(|name| {
                (
                    self.rooms[name].edits.staged.is_empty(),
                    !self.rooms[name].main,
                )
            });
            if self.schedule_edits(&order, budget, stream, commands, editor)? {
                return Ok(());
            }
            order.sort_by_key(|name| !self.rooms[name].main);
        }
        let free = self.budgets.gpu_bytes - self.reserved;
        // Optional loads leave room for the next set of mandatory Coarse jobs.
        let (read_headroom, gpu_headroom) = if parallel {
            self.coarse_headroom()
        } else {
            (0, 0)
        };
        let optional_read = self.budgets.read_bytes.saturating_sub(read_headroom);
        let optional_gpu = free.saturating_sub(gpu_headroom);
        // Complete the mandatory coverage of admitted views before admitting detail.
        for (prefetch, name) in [false, true]
            .into_iter()
            .flat_map(|prefetch| order.iter().map(move |name| (prefetch, name)))
        {
            let room = &self.rooms[name];
            if !room.allowed || room.failed || room.edits.pending() {
                continue;
            }
            let coarse_free = if prefetch { optional_gpu } else { free };
            let Some(coord) = room.next_coarse(prefetch, coarse_free) else {
                continue;
            };
            let r = Request::coarse(name, room, coord);
            if parallel && prefetch && r.cost.read > optional_read {
                continue;
            }
            if r.cost.gpu > self.device_limit {
                return Err(io::Error::other(
                    "terrain page exceeds adapter buffer limit",
                ));
            }
            if r.cost.gpu <= free {
                return self.start(r, editor);
            }
            return self.make_coarse_space(r.cost.gpu, recovery.take(), budget, stream, commands);
        }
        // Releases already in flight can fund a larger replacement. Wait for their ACK
        // instead of rebuilding the same reduced page on every individual release.
        let retiring: u64 = self.retired.iter().map(|r| r.request.cost.gpu).sum();
        let replacement_gpu = (free + retiring)
            .saturating_sub(gpu_headroom)
            .min(self.device_limit);
        for name in order {
            let room = &self.rooms[&name];
            if !room.allowed || room.failed || !room.ready {
                continue;
            }
            for (_, i) in room.detail_candidates(radius) {
                let room = self.rooms.get_mut(&name).expect("admitted room");
                let page = room.pages.get_mut(&i).expect("resident page");
                let demand = *page
                    .fine_demand
                    .get_or_insert_with(|| room.source.fine_demand(page.coarse.request.coord));
                let cost = demand.reserve(optional_gpu.min(self.device_limit));
                if let Some(fine) = &page.fine {
                    // Rebuild an existing draw only when its full target fits alongside it.
                    let target = demand.reserve(replacement_gpu);
                    if cost.grass_candidates < target.grass_candidates
                        || cost.grass_candidates <= fine.allocation.request.cost.grass_candidates
                    {
                        continue;
                    }
                }
                let r = Request {
                    digest: None,
                    generation: 0,
                    edit_epoch: 0,
                    lod: TerrainLod::Fine,
                    view: if room.main { "main" } else { "portal" },
                    cost,
                    ..page.coarse.request.clone()
                };
                if r.cost.read <= optional_read
                    && r.cost.gpu <= optional_gpu
                    && r.cost.gpu <= self.device_limit
                {
                    page.held = false;
                    return self.start(r, editor);
                }
                if !page.held {
                    page.held = true;
                    self.note("hold", &r, None, 0, GrassCounts::default())?;
                }
            }
        }
        Ok(())
    }

    fn make_coarse_space(
        &mut self,
        requested: u64,
        recovery: Option<CoarseRecovery>,
        budget: &mut FrameBudget<impl FnMut() -> Instant>,
        stream: &mut Stream,
        commands: &mut Commands,
    ) -> io::Result<()> {
        // Pending releases stay charged until render-world acknowledgement.
        let shortfall = requested - (self.budgets.gpu_bytes - self.reserved);
        let mut pending: u64 = self.retired.iter().map(|a| a.request.cost.gpu).sum();
        let mut recovery = recovery.unwrap_or_default();
        while pending < shortfall && self.retired.len() < RETIREMENT_BACKLOG {
            let first = self.retired.len();
            let Some(step) =
                budget.run(|| Some(self.recover_coarse_page(&mut recovery, stream, commands)))
            else {
                self.coarse_recovery = Some(recovery);
                break;
            };
            if !step? {
                break;
            }
            pending += self.retired[first..]
                .iter()
                .map(|a| a.request.cost.gpu)
                .sum::<u64>();
        }
        Ok(())
    }

    fn recover_coarse_page(
        &mut self,
        recovery: &mut CoarseRecovery,
        stream: &mut Stream,
        commands: &mut Commands,
    ) -> io::Result<bool> {
        let Some((name, index)) = self.next_resident_page(recovery.after.as_ref()) else {
            if !recovery.spare_coarse {
                recovery.spare_coarse = true;
                recovery.after = None;
                return Ok(true);
            }
            // Changed demand can make a page we already visited disposable.
            if recovery.revisit {
                self.coarse_recovery = Some(CoarseRecovery::default());
            }
            return Ok(false);
        };
        let room = &self.rooms[&name];
        let page = &room.pages[&index];
        if !recovery.spare_coarse {
            if page.fine.is_some() {
                self.downgrade(&name, index, stream, commands)?;
            }
        } else if room.source.local()
            && (!room.allowed || !room.cores.contains(page.coarse.request.coord))
            && self.has_evict_space(room, page)
        {
            self.evict_page(&name, index, stream, commands)?;
        }
        recovery.after = Some((name, index));
        Ok(true)
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Terrain residency binds the admitted page to its room"
)]
pub(crate) fn update(
    mut terrain: ResMut<TerrainStream>,
    mut stream: ResMut<Stream>,
    pilot: Res<Pilot>,
    surface: Res<Surface>,
    editor: Option<Res<Editor>>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut compact: Option<compact::UploadAssets>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    mut fading_blades: Option<ResMut<Assets<grass::FadingBladeMaterial>>>,
    mut commands: Commands,
    mut exit: MessageWriter<AppExit>,
) {
    #[cfg(feature = "tracy")]
    let _zone = info_span!("streaming.update.terrain").entered();
    let start = terrain.trace.is_some().then(std::time::Instant::now);
    terrain.begin_update();
    let mut pages = PageAssets {
        meshes: &mut meshes,
        compact: compact.as_mut(),
    };
    let result = (|| -> io::Result<()> {
        let radius = terrain.radius();
        terrain.needs_work |= terrain.evaluated_radius.replace(radius) != Some(radius);
        terrain.sync_rooms(&stream, &pilot, &surface, &mut materials)?;
        for (space, (epoch, dirty, samples)) in std::mem::take(&mut stream.terrain_changes) {
            if terrain
                .rooms
                .get(space.as_str())
                .is_some_and(|r| r.source.local() && r.source.is_editor())
            {
                terrain.change_live(&space, epoch, dirty, samples)?;
            } else {
                terrain.changed(&space, epoch, dirty)?;
            }
        }
        let changed = std::mem::take(&mut terrain.needs_work);
        if changed
            || terrain.job.is_some()
            || !terrain.coarse_jobs.is_empty()
            || terrain.residency_scan.pending()
            || terrain.coarse_recovery.is_some()
        {
            let mut residency = FrameBudget::new(terrain.residency_budget, Instant::now);
            if changed {
                terrain.withdraw_editor_terrain(&mut residency, &mut stream, &mut commands)?;
                terrain.residency_scan.requested = true;
                if let Some(recovery) = &mut terrain.coarse_recovery {
                    recovery.revisit = true;
                }
            }
            terrain.poll(
                &mut stream,
                &mut pages,
                &mut materials,
                fading_blades.as_deref_mut(),
                &mut commands,
            )?;
            for (space, room) in &terrain.rooms {
                stream.set_coverage(space, room.covered());
            }
            terrain.schedule(
                &mut residency,
                &mut stream,
                &mut commands,
                editor.as_deref(),
            )?;
            terrain.reconcile(&mut residency, &mut stream, &mut commands)?;
        }
        let terrain = &mut *terrain;
        terrain.overview.update(
            terrain.frame,
            Instant::now(),
            &terrain.vfs,
            terrain.delay,
            terrain.device_limit,
            &mut terrain.rooms,
            &mut stream,
            &mut pages,
            &mut commands,
            editor.as_deref(),
        )?;
        if let Some(editor) = &editor {
            terrain.advance_live(editor, &mut stream, &mut commands)?;
        }
        Ok(())
    })();
    if let Some(start) = start {
        terrain.update_duration = start.elapsed();
    }
    if let Err(e) = result {
        error!("terrain streaming: {e}");
        exit.write(AppExit::error());
    }
}
pub(crate) fn observe_gpu(
    mut world: ResMut<MainWorld>,
    meshes: Res<RenderAssets<RenderMesh>>,
    allocator: Res<MeshAllocator>,
    gpu: compact::Gpu,
    images: Res<RenderAssets<GpuImage>>,
    device: Res<RenderDevice>,
) {
    #[cfg(feature = "tracy")]
    let _zone = info_span!("streaming.ack.terrain").entered();
    let mut stream = world.resource_mut::<TerrainStream>();
    let limit = device.limits().max_buffer_size;
    stream.needs_work |= stream.device_limit != limit;
    stream.device_limit = limit;
    if let Some(grass) = &mut stream.grass_surface
        && !grass.confirm(&images, &gpu.materials)
    {
        return;
    }
    let result = (|| -> io::Result<()> {
        stream
            .overview
            .observe(Instant::now(), &meshes, &allocator, &gpu)?;
        if let Some(job) = stream.job.take() {
            stream.job = stream.observe_job(job, &meshes, &allocator, &gpu)?;
        }
        for _ in 0..stream.coarse_jobs.len() {
            let job = stream.coarse_jobs.pop_front().expect("bounded coarse job");
            if let Some(job) = stream.observe_job(job, &meshes, &allocator, &gpu)? {
                stream.coarse_jobs.push_back(job);
            }
        }
        let mut released_grass = false;
        for i in (0..stream.retired.len()).rev() {
            if stream.retired[i]
                .compact
                .as_ref()
                .is_none_or(|ids| ids.released(&gpu))
                && stream.retired[i].ids.iter().all(|id| {
                    meshes.get(*id).is_none()
                        && allocator.mesh_vertex_slice(id).is_none()
                        && allocator.mesh_index_slice(id).is_none()
                })
            {
                let old = stream.retired.swap_remove(i);
                if let Some(ids) = &old.compact {
                    ids.note("gpu_release", old.ids[0]);
                }
                released_grass |= old.counts.meshes > 0;
                stream.reserved -= old.request.cost.gpu;
                stream.needs_work = true;
                stream.note("gpu_release", &old.request, Some(old.ids[0]), 0, old.counts)?;
            }
        }
        if released_grass {
            stream
                .grass_materials
                .retain(|_, material| material.strong_count() > 0);
            stream
                .fading_blade_materials
                .retain(|_, material| material.strong_count() > 0);
        }
        Ok(())
    })();
    if let Err(e) = result {
        error!("terrain GPU residency: {e}");
        world.write_message(AppExit::error());
    }
}

pub(crate) fn install_grass(app: &mut App) {
    let style = app
        .world()
        .resource::<TerrainStream>()
        .appearance
        .as_ref()
        .and_then(|appearance| appearance.grass);
    if let Some(style) = style {
        let mut mask = None;
        if style.compact_tufts {
            let templates = compact::Templates::install(app, style);
            mask = templates.mask.as_ref().map(Handle::id);
            app.world_mut().resource_mut::<Stream>().tuft_templates = Some(templates);
            let mut stream = app.world_mut().resource_mut::<TerrainStream>();
            stream.shared_grass_bytes = compact::shared_bytes(style.compact_tuft_cards);
            stream.reserved += stream.shared_grass_bytes;
        }
        let surface = grass::Surface::install(app, style, mask);
        app.world_mut()
            .resource_mut::<TerrainStream>()
            .grass_surface = Some(surface);
    }
}
